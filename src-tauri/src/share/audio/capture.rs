//! Real cross-platform audio capture (`cpal 0.18.2`):
//! - System audio loopback: opens the chosen `system_device_id` or
//!   `host.default_output_device()` with `build_input_stream` (native WASAPI
//!   `AUDCLNT_STREAMFLAGS_LOOPBACK` on Windows & CoreAudio Process Tap on macOS!).
//! - Microphone: opens `mic_device_id` (or `device_id`) or `host.default_input_device()`.
//! - Resamples each stream independently with stateful `LinearResampler` -> 48 kHz stereo,
//!   applies live `input_gain` + Push-to-Talk gate on mic, mixes, encodes via
//!   persistent `OpusEncoderSession`, and streams binary packets over a
//!   persistent mTLS `audio-stream` connection.

use crate::error::{codes, StableError};
use crate::share::audio::{
    codec::{mix_stereo_f32, to_stereo_f32, LinearResampler, OpusEncoderSession},
    compute_rms_level, match_device_name, set_active_capture_device, AudioConfig, AudioDeviceInfo,
    AUDIO_SAMPLE_RATE, FRAME_SAMPLES_PER_CH, LIVE_INPUT_GAIN, LIVE_TX_LEVEL,
};
use crate::share::frames::write_audio_packet;
use crate::share::state::ShareState;

#[cfg(feature = "share-audio")]
fn device_label(device: &cpal::Device) -> String {
    use cpal::traits::DeviceTrait;
    device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_default()
}

#[cfg(feature = "share-audio")]
pub fn list_device_infos() -> Vec<AudioDeviceInfo> {
    use cpal::traits::HostTrait;
    let mut out = Vec::new();
    for host_id in cpal::available_hosts() {
        let Ok(host) = cpal::host_from_id(host_id) else {
            continue;
        };
        let host_name = format!("{:?}", host.id());
        if let Ok(devices) = host.input_devices() {
            for d in devices {
                let name = device_label(&d);
                if !name.trim().is_empty() {
                    out.push(AudioDeviceInfo {
                        id: format!("{host_name}/{name}/in"),
                        name,
                        kind: "input".to_string(),
                    });
                }
            }
        }
        if let Ok(devices) = host.output_devices() {
            for d in devices {
                let name = device_label(&d);
                if !name.trim().is_empty() {
                    out.push(AudioDeviceInfo {
                        id: format!("{host_name}/{name}/out"),
                        name,
                        kind: "output".to_string(),
                    });
                }
            }
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    out.dedup_by(|a, b| a.id == b.id);
    out
}

pub fn spawn_capture_loop(
    state: ShareState,
    ip: String,
    port: u16,
    fingerprint: String,
    own_fp: String,
) -> Result<(), StableError> {
    #[cfg(not(feature = "share-audio"))]
    {
        let _ = (ip, port, fingerprint, own_fp);
        if let Ok(mut inner) = state.lock() {
            inner.audio_last_error = Some("share audio: disabled in this build".to_string());
        }
        Err(StableError::new(
            codes::INTERNAL,
            "share audio: disabled in this build",
        ))
    }
    #[cfg(feature = "share-audio")]
    {
        let cfg = {
            let mut inner = state.lock()?;
            if inner.audio_streaming {
                return Ok(());
            }
            inner.audio_config.validate_capture()?;
            inner.audio_streaming = true;
            inner.audio_last_error = None;
            inner.audio_config.clone()
        };
        set_live_from_cfg(&cfg);
        std::thread::Builder::new()
            .name("vault-share-audio-cap".into())
            .spawn(move || {
                run_capture_blocking(state, ip, port, fingerprint, own_fp);
            })
            .map_err(|e| StableError::new(codes::INTERNAL, format!("audio capture thread: {e}")))?;
        Ok(())
    }
}

pub fn stop_capture_loop(state: &ShareState) -> Result<(), StableError> {
    state.lock()?.audio_streaming = false;
    Ok(())
}

fn set_live_from_cfg(cfg: &AudioConfig) {
    super::set_input_gain(cfg.input_gain);
    super::sync_ptt_hotkey(&cfg.ptt_hotkey);
}

#[cfg(feature = "share-audio")]
fn run_capture_blocking(
    state: ShareState,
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
            finish_capture_error(&state, format!("share audio runtime: {e}"));
            return;
        }
    };
    let res = rt.block_on(capture_until_stopped(
        state.clone(),
        &ip,
        port,
        &fingerprint,
        &own_fp,
    ));
    LIVE_TX_LEVEL.store(0, std::sync::atomic::Ordering::Relaxed);
    set_active_capture_device(String::new());
    if let Err(e) = res {
        finish_capture_error(&state, e.message);
    } else if let Ok(mut inner) = state.lock() {
        inner.audio_streaming = false;
    }
}

#[cfg(feature = "share-audio")]
fn finish_capture_error(state: &ShareState, msg: String) {
    eprintln!("[share] audio capture: {msg}");
    if let Ok(mut inner) = state.lock() {
        inner.audio_streaming = false;
        inner.audio_last_error = Some(msg);
    }
}

#[cfg(feature = "share-audio")]
#[allow(dead_code)]
enum CaptureBackend {
    Cpal(cpal::Stream),
    #[cfg(windows)]
    WinProcess(super::win_loopback::WinProcessLoopbackCapture),
}

#[cfg(feature = "share-audio")]
struct StreamSource {
    _stream: CaptureBackend,
    rx: std::sync::mpsc::Receiver<Vec<f32>>,
    resampler: LinearResampler,
    src_ch: usize,
    buf: Vec<f32>,
    label: String,
}

#[cfg(feature = "share-audio")]
fn build_typed_input<T>(
    device: &cpal::Device,
    cfg: cpal::StreamConfig,
    tx: std::sync::mpsc::SyncSender<Vec<f32>>,
) -> Result<cpal::Stream, StableError>
where
    T: cpal::SizedSample,
    f32: cpal::FromSample<T>,
{
    use cpal::traits::DeviceTrait;
    device
        .build_input_stream(
            cfg,
            move |data: &[T], _| {
                let f: Vec<f32> = data.iter().map(|&s| s.to_sample::<f32>()).collect();
                let _ = tx.try_send(f);
            },
            |e| eprintln!("[share] audio capture stream error: {e}"),
            None,
        )
        .map_err(|e| StableError::new(codes::INTERNAL, format!("build capture stream: {e}")))
}

#[cfg(feature = "share-audio")]
fn open_capture_source(
    device: &cpal::Device,
    is_loopback_output: bool,
) -> Result<StreamSource, StableError> {
    use cpal::traits::{DeviceTrait, StreamTrait};
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    let dev_name = device_label(device);
    let supported = if is_loopback_output {
        device
            .default_output_config()
            .map_err(|e| fail(format!("loopback config: {e}")))?
    } else {
        device
            .default_input_config()
            .map_err(|e| fail(format!("mic config: {e}")))?
    };
    let from_rate = supported.sample_rate();
    let src_ch = (supported.channels() as usize).max(1);
    let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<f32>>(64);
    let cfg = supported.config();
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => build_typed_input::<f32>(device, cfg, tx)?,
        cpal::SampleFormat::F64 => build_typed_input::<f64>(device, cfg, tx)?,
        cpal::SampleFormat::I16 => build_typed_input::<i16>(device, cfg, tx)?,
        cpal::SampleFormat::I24 => build_typed_input::<cpal::I24>(device, cfg, tx)?,
        cpal::SampleFormat::I32 => build_typed_input::<i32>(device, cfg, tx)?,
        cpal::SampleFormat::I8 => build_typed_input::<i8>(device, cfg, tx)?,
        cpal::SampleFormat::I64 => build_typed_input::<i64>(device, cfg, tx)?,
        cpal::SampleFormat::U8 => build_typed_input::<u8>(device, cfg, tx)?,
        cpal::SampleFormat::U16 => build_typed_input::<u16>(device, cfg, tx)?,
        cpal::SampleFormat::U24 => build_typed_input::<cpal::U24>(device, cfg, tx)?,
        cpal::SampleFormat::U32 => build_typed_input::<u32>(device, cfg, tx)?,
        cpal::SampleFormat::U64 => build_typed_input::<u64>(device, cfg, tx)?,
        fmt => return Err(fail(format!("unsupported capture sample format: {fmt:?}"))),
    };
    stream
        .play()
        .map_err(|e| fail(format!("start capture stream: {e}")))?;
    Ok(StreamSource {
        _stream: CaptureBackend::Cpal(stream),
        rx,
        resampler: LinearResampler::new(from_rate, AUDIO_SAMPLE_RATE, 2),
        src_ch,
        buf: Vec::new(),
        label: format!("{dev_name} ({from_rate} Hz, {src_ch}ch)"),
    })
}

#[cfg(feature = "share-audio")]
fn find_device(
    host: &cpal::Host,
    wanted: Option<&str>,
    is_output: bool,
) -> Option<cpal::Device> {
    use cpal::traits::HostTrait;
    if let Some(id) = wanted.map(str::trim).filter(|s| !s.is_empty()) {
        let iter = if is_output {
            host.output_devices().ok()
        } else {
            host.input_devices().ok()
        };
        if let Some(devs) = iter {
            for d in devs {
                let name = device_label(&d);
                if match_device_name(&name, id) {
                    return Some(d);
                }
            }
        }
    }
    if is_output {
        host.default_output_device()
    } else {
        host.default_input_device()
    }
}

#[cfg(feature = "share-audio")]
async fn capture_until_stopped(
    state: ShareState,
    ip: &str,
    port: u16,
    fingerprint: &str,
    own_fp: &str,
) -> Result<(), StableError> {
    let host = cpal::default_host();
    let cfg = state
        .lock()
        .map(|i| i.audio_config.clone())
        .unwrap_or_default();

    let mut used_process_loopback = false;
    let wants_virtual_sink = cfg
        .system_device_id
        .as_deref()
        .map(super::is_virtual_audio_device_name)
        .unwrap_or(false);
    let mut sys_src = if cfg.share_system {
        #[cfg(windows)]
        let process_attempt = if !wants_virtual_sink {
            match super::win_loopback::WinProcessLoopbackCapture::open_excluding_self() {
                Ok(opened) => {
                    used_process_loopback = true;
                    Some(StreamSource {
                        _stream: CaptureBackend::WinProcess(opened.capture),
                        rx: opened.rx,
                        resampler: LinearResampler::new(opened.sample_rate, AUDIO_SAMPLE_RATE, 2),
                        src_ch: opened.channels,
                        buf: Vec::new(),
                        label: format!(
                            "Project Vault Speaker ({} Hz, {}ch)",
                            opened.sample_rate, opened.channels
                        ),
                    })
                }
                Err(e) => {
                    eprintln!("[share] Windows process loopback unavailable ({e}); falling back to endpoint loopback");
                    None
                }
            }
        } else {
            None
        };
        #[cfg(not(windows))]
        let process_attempt: Option<StreamSource> = None;

        if let Some(src) = process_attempt {
            Some(src)
        } else {
            let dev = find_device(&host, cfg.system_device_id.as_deref(), true).ok_or_else(|| {
                StableError::new(codes::INTERNAL, "share audio: no output device for system loopback")
            })?;
            Some(open_capture_source(&dev, true)?)
        }
    } else {
        None
    };

    #[cfg(windows)]
    let mut local_mute_guard = if used_process_loopback && cfg.mute_local_output {
        match super::win_loopback::LocalEndpointMuteGuard::mute_all_active_renders() {
            Ok((guard, count)) => {
                if let Some(ref mut src) = sys_src {
                    src.label = format!("Project Vault Speaker (local muted · {count} out, 48000 Hz, 2ch)");
                }
                Some(guard)
            }
            Err(e) => {
                eprintln!("[share] local speaker mute failed: {e}");
                if let Ok(mut inner) = state.lock() {
                    inner.audio_last_error = Some(format!("local speaker mute failed: {e}"));
                }
                None
            }
        }
    } else {
        None
    };
    #[cfg(not(windows))]
    let _ = (used_process_loopback, wants_virtual_sink);
    #[cfg(windows)]
    let _ = wants_virtual_sink;

    let mut mic_src = if cfg.share_mic {
        let mic_id = cfg
            .mic_device_id
            .as_deref()
            .or(cfg.device_id.as_deref());
        let dev = find_device(&host, mic_id, false).ok_or_else(|| {
            StableError::new(codes::INTERNAL, "share audio: no microphone input device found")
        })?;
        Some(open_capture_source(&dev, false)?)
    } else {
        None
    };

    if sys_src.is_none() && mic_src.is_none() {
        return Err(StableError::new(
            codes::INTERNAL,
            "share audio: no capture source selected",
        ));
    }

    let labels: Vec<String> = [
        sys_src.as_ref().map(|s| s.label.clone()),
        mic_src.as_ref().map(|m| m.label.clone()),
    ]
    .into_iter()
    .flatten()
    .collect();
    set_active_capture_device(labels.join(" + "));

    let channels = if cfg.channels == 1 { 1u8 } else { 2u8 };
    let mut encoder = OpusEncoderSession::new(channels, cfg.bitrate, cfg.share_system)?;
    let frame_samples = FRAME_SAMPLES_PER_CH * 2; // always mix in stereo 48kHz
    let max_buf_samples = frame_samples * 8;
    let mut seq: u32 = 1;
    let mut tls_opt: Option<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> = None;
    let mut backoff_ms = 200u64;
    let mut cand_idx: usize = 0;
    let start_instant = std::time::Instant::now();

    let mut ticker = tokio::time::interval(std::time::Duration::from_millis(20));
    loop {
        ticker.tick().await;
        let (streaming, enabled, mic_mode, mute_local) = state
            .lock()
            .map(|i| {
                (
                    i.audio_streaming,
                    i.enabled && i.audio_config.enabled,
                    i.audio_config.mic_mode,
                    i.audio_config.mute_local_output,
                )
            })
            .unwrap_or((false, false, super::MicMode::Always, true));
        if !streaming || !enabled {
            break;
        }
        #[cfg(windows)]
        if used_process_loopback {
            if mute_local && local_mute_guard.is_none() {
                match super::win_loopback::LocalEndpointMuteGuard::mute_all_active_renders() {
                    Ok((guard, count)) => {
                        local_mute_guard = Some(guard);
                        if let Some(ref mut src) = sys_src {
                            src.label = format!("Project Vault Speaker (local muted · {count} out, 48000 Hz, 2ch)");
                        }
                        let labels: Vec<String> = [
                            sys_src.as_ref().map(|s| s.label.clone()),
                            mic_src.as_ref().map(|m| m.label.clone()),
                        ]
                        .into_iter()
                        .flatten()
                        .collect();
                        set_active_capture_device(labels.join(" + "));
                    }
                    Err(e) => {
                        if let Ok(mut inner) = state.lock() {
                            inner.audio_last_error = Some(format!("local speaker mute failed: {e}"));
                        }
                    }
                }
            } else if !mute_local && local_mute_guard.is_some() {
                local_mute_guard = None;
                if let Some(ref mut src) = sys_src {
                    src.label = "Project Vault Speaker (local audible, 48000 Hz, 2ch)".to_string();
                }
                let labels: Vec<String> = [
                    sys_src.as_ref().map(|s| s.label.clone()),
                    mic_src.as_ref().map(|m| m.label.clone()),
                ]
                .into_iter()
                .flatten()
                .collect();
                set_active_capture_device(labels.join(" + "));
            }
        }
        #[cfg(not(windows))]
        let _ = mute_local;

        if let Some(ref mut src) = sys_src {
            while let Ok(chunk) = src.rx.try_recv() {
                let stereo = to_stereo_f32(&chunk, src.src_ch);
                src.buf.extend(src.resampler.process(&stereo));
            }
            if src.buf.len() > max_buf_samples {
                let excess = src.buf.len() - max_buf_samples;
                src.buf.drain(..excess);
            }
        }
        if let Some(ref mut src) = mic_src {
            while let Ok(chunk) = src.rx.try_recv() {
                let stereo = to_stereo_f32(&chunk, src.src_ch);
                src.buf.extend(src.resampler.process(&stereo));
            }
            if src.buf.len() > max_buf_samples {
                let excess = src.buf.len() - max_buf_samples;
                src.buf.drain(..excess);
            }
        }

        let sys_ready = sys_src.as_ref().map(|s| s.buf.len() / frame_samples).unwrap_or(0);
        let mic_ready = mic_src.as_ref().map(|m| m.buf.len() / frame_samples).unwrap_or(0);
        let ready_frames = sys_ready.max(mic_ready).min(4);
        if ready_frames == 0 {
            // Note: WASAPI loopback may stop emitting frames during total system silence;
            // meter gently drops to 0 when idle.
            LIVE_TX_LEVEL.store(0, std::sync::atomic::Ordering::Relaxed);
            continue;
        }

        let gain = LIVE_INPUT_GAIN.load(std::sync::atomic::Ordering::Relaxed) as f32 / 100.0;
        let ptt_ok = mic_mode == super::MicMode::Always || crate::share::capture::is_ptt_held();

        for _ in 0..ready_frames {
            let sys_frame: Vec<f32> = if let Some(ref mut s) = sys_src {
                if s.buf.len() >= frame_samples {
                    s.buf.drain(..frame_samples).collect()
                } else {
                    vec![0.0; frame_samples]
                }
            } else {
                Vec::new()
            };
            let mic_frame: Vec<f32> = if let Some(ref mut m) = mic_src {
                if m.buf.len() >= frame_samples {
                    let mut f: Vec<f32> = m.buf.drain(..frame_samples).collect();
                    if !ptt_ok {
                        f.fill(0.0);
                    } else if (gain - 1.0).abs() > 0.001 {
                        for s in &mut f {
                            *s = (*s * gain).clamp(-1.0, 1.0);
                        }
                    }
                    f
                } else {
                    vec![0.0; frame_samples]
                }
            } else {
                Vec::new()
            };

            let mixed_stereo = match (sys_frame.is_empty(), mic_frame.is_empty()) {
                (false, false) => mix_stereo_f32(&sys_frame, &mic_frame),
                (false, true) => sys_frame,
                (true, false) => mic_frame,
                (true, true) => vec![0.0; frame_samples],
            };
            LIVE_TX_LEVEL.store(
                compute_rms_level(&mixed_stereo),
                std::sync::atomic::Ordering::Relaxed,
            );

            let encode_pcm = if channels == 1 {
                mixed_stereo
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|f| (f[0] + f[1]) * 0.5)
                    .collect::<Vec<f32>>()
            } else {
                mixed_stereo
            };

            let Ok(opus_pkt) = encoder.encode(&encode_pcm) else {
                continue;
            };

            if tls_opt.is_none() {
                let own_id = crate::share::tls::ensure_identity(&state).ok();
                let pres = crate::share::net::FramePresence::from_state(&state, own_fp);
                let cands = state
                    .lock()
                    .ok()
                    .and_then(|inner| crate::share::commands::peer_dial_candidates_locked(&inner, fingerprint))
                    .map(|(c, _, _)| c)
                    .filter(|c| !c.is_empty())
                    .unwrap_or_else(|| vec![ip.to_string()]);
                let dial_ip = cands[cand_idx % cands.len()].clone();
                match crate::share::net::open_audio_stream(
                    &dial_ip,
                    port,
                    fingerprint,
                    &pres,
                    own_id.as_deref(),
                )
                .await
                {
                    Ok(tls) => {
                        tls_opt = Some(tls);
                        backoff_ms = 200;
                        cand_idx = 0;
                        crate::share::commands::remember_working_peer_ip(&state, fingerprint, &dial_ip);
                    }
                    Err(e) => {
                        cand_idx = cand_idx.wrapping_add(1);
                        eprintln!("[share] audio stream dial {dial_ip}:{port} failed: {e}");
                        tokio::time::sleep(std::time::Duration::from_millis(backoff_ms)).await;
                        backoff_ms = (backoff_ms * 2).min(3_000);
                        break;
                    }
                }
            }

            if let Some(ref mut tls) = tls_opt {
                let ts_ms = start_instant.elapsed().as_millis() as u32;
                if let Err(e) = write_audio_packet(tls, seq, ts_ms, channels, &opus_pkt).await {
                    eprintln!("[share] audio stream send err: {e}");
                    tls_opt = None;
                }
                seq = seq.wrapping_add(1).max(1);
            }
        }
    }
    if let Some(mut tls) = tls_opt {
        let _ = crate::share::frames::write_frame(
            &mut tls,
            &serde_json::json!({ "kind": "audio-stop" }),
        )
        .await;
        crate::share::net::shutdown_stream(&mut tls).await;
    }
    Ok(())
}
