//! Lock-free real-time audio playout:
//! - Resamples decoded 48 kHz Opus PCM to the output device's native sample rate
//!   and channel count BEFORE writing into the lock-free `SpscRing`.
//! - Audio callback reads strictly from `SpscRing` with zero mutex locks!
//! - Supports ALL CPAL PCM sample formats (`F32`, `F64`, `I8..I64`, `U8..U64`),
//!   exact device matching, atomic generation-based device switching, dynamic
//!   60 ms prime threshold, and real-time `LIVE_RX_LEVEL` metering.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::error::{codes, StableError};

use super::codec::{stereo_to_channels_f32, to_stereo_f32, LinearResampler, OpusDecoderSession};
use super::ring::SpscRing;
use super::{
    compute_rms_level, match_device_name, set_active_output_device, AUDIO_SAMPLE_RATE,
    FRAME_SAMPLES_PER_CH, LIVE_OUTPUT_MUTED, LIVE_OUTPUT_VOLUME, LIVE_RX_LEVEL,
};
use crate::share::state::ShareState;

static RING: OnceLock<Arc<SpscRing>> = OnceLock::new();
static OUTPUT_RUNNING: AtomicBool = AtomicBool::new(false);
static OUTPUT_STOPPED: AtomicBool = AtomicBool::new(false);
static OUTPUT_GEN: AtomicU64 = AtomicU64::new(1);
static WANTED_OUTPUT_DEV: OnceLock<Mutex<Option<String>>> = OnceLock::new();
static RESAMPLER_SLOT: OnceLock<Mutex<(u32, usize, LinearResampler)>> = OnceLock::new();

fn ring() -> &'static Arc<SpscRing> {
    // Hold up to ~680ms @ 48kHz stereo; prime threshold updated dynamically on stream open.
    RING.get_or_init(|| Arc::new(SpscRing::new(65_536, FRAME_SAMPLES_PER_CH * 2 * 3)))
}

fn resampler_slot() -> &'static Mutex<(u32, usize, LinearResampler)> {
    RESAMPLER_SLOT.get_or_init(|| {
        Mutex::new((
            AUDIO_SAMPLE_RATE,
            2,
            LinearResampler::new(AUDIO_SAMPLE_RATE, AUDIO_SAMPLE_RATE, 2),
        ))
    })
}

fn wanted_slot() -> &'static Mutex<Option<String>> {
    WANTED_OUTPUT_DEV.get_or_init(|| Mutex::new(None))
}

pub fn enqueue_legacy_packets(state: &ShareState, packets: &[Vec<u8>]) {
    if let Ok(mut dec) = OpusDecoderSession::new(2) {
        for pkt in packets {
            if let Ok(pcm) = dec.decode(pkt) {
                push_decoded_pcm(state, &pcm, 2);
            }
        }
    }
}

pub fn push_decoded_pcm(state: &ShareState, pcm: &[f32], src_channels: u8) {
    let stereo = to_stereo_f32(pcm, usize::from(src_channels.max(1)));
    let (res_ch, resampled) = if let Ok(mut guard) = resampler_slot().lock() {
        let (_rate, ch, ref mut res) = *guard;
        let out_ch = ch.max(1);
        let at_rate = res.process(&stereo);
        (out_ch, stereo_to_channels_f32(&at_rate, out_ch))
    } else {
        (2usize, stereo)
    };
    ring().push_slice(&resampled);
    let q_frames = ring().len() / (FRAME_SAMPLES_PER_CH * res_ch).max(1);
    let wanted_dev = if let Ok(mut inner) = state.lock() {
        inner.audio_last_rx_ms = crate::share::net::now_ms();
        inner.audio_queue_depth = q_frames;
        inner.audio_config.output_device_id.clone()
    } else {
        None
    };
    ensure_output_stream(state.clone(), wanted_dev);
}

pub fn stop_output_stream() {
    OUTPUT_STOPPED.store(true, Ordering::SeqCst);
    OUTPUT_GEN.fetch_add(1, Ordering::SeqCst);
    ring().clear();
    LIVE_RX_LEVEL.store(0, Ordering::Relaxed);
    set_active_output_device(String::new());
}

pub fn notify_output_device_changed(state: ShareState, device_id: Option<String>) {
    if let Ok(mut g) = wanted_slot().lock() {
        *g = device_id.clone();
    }
    ring().clear();
    OUTPUT_GEN.fetch_add(1, Ordering::SeqCst);
    let should_run = state
        .lock()
        .map(|i| i.enabled && i.audio_config.enabled)
        .unwrap_or(false);
    if should_run {
        OUTPUT_STOPPED.store(false, Ordering::SeqCst);
        ensure_output_stream(state, device_id);
    } else {
        OUTPUT_STOPPED.store(true, Ordering::SeqCst);
    }
}

fn ensure_output_stream(state: ShareState, wanted_dev: Option<String>) {
    #[cfg(not(feature = "share-audio"))]
    {
        let _ = (state, wanted_dev);
    }
    #[cfg(feature = "share-audio")]
    {
        if let Ok(mut g) = wanted_slot().lock() {
            if *g != wanted_dev {
                *g = wanted_dev;
                OUTPUT_GEN.fetch_add(1, Ordering::SeqCst);
            }
        }
        OUTPUT_STOPPED.store(false, Ordering::SeqCst);
        if OUTPUT_RUNNING.swap(true, Ordering::SeqCst) {
            return;
        }
        std::thread::Builder::new()
            .name("vault-share-audio-play".into())
            .spawn(move || {
                run_output_worker(state);
                LIVE_RX_LEVEL.store(0, Ordering::Relaxed);
                set_active_output_device(String::new());
                OUTPUT_RUNNING.store(false, Ordering::SeqCst);
            })
            .ok();
    }
}

/// Play a short 440 Hz stereo test chime through the active playback device.
pub fn play_test_tone(state: &ShareState) -> Result<(), StableError> {
    let (enabled, audio_enabled) = {
        let inner = state.lock()?;
        (inner.enabled, inner.audio_config.enabled)
    };
    if !enabled {
        return Err(StableError::new(
            codes::INTERNAL,
            "share audio: enable Vault Share first",
        ));
    }
    if !audio_enabled {
        return Err(StableError::new(
            codes::INTERNAL,
            "share audio: enable Incoming Audio Playback first",
        ));
    }
    // 300 ms @ 48 kHz = 15 frames of 960 samples/ch stereo, with 15 ms cosine fade edges.
    let total_frames = FRAME_SAMPLES_PER_CH * 15;
    let fade_frames = 720usize;
    let freq = 440.0_f32;
    let mut pcm = Vec::with_capacity(total_frames * 2);
    for i in 0..total_frames {
        let t = i as f32 / AUDIO_SAMPLE_RATE as f32;
        let env = if i < fade_frames {
            0.5 - 0.5 * ((std::f32::consts::PI * i as f32) / fade_frames as f32).cos()
        } else if i >= total_frames - fade_frames {
            let rem = total_frames - 1 - i;
            0.5 - 0.5 * ((std::f32::consts::PI * rem as f32) / fade_frames as f32).cos()
        } else {
            1.0
        };
        let s = (2.0 * std::f32::consts::PI * freq * t).sin() * 0.25 * env;
        pcm.push(s);
        pcm.push(s);
    }
    push_decoded_pcm(state, &pcm, 2);
    Ok(())
}

#[cfg(feature = "share-audio")]
fn find_output_device(host: &cpal::Host, wanted_dev: Option<&str>) -> Option<cpal::Device> {
    use cpal::traits::{DeviceTrait, HostTrait};
    if let Some(id) = wanted_dev.map(str::trim).filter(|s| !s.is_empty()) {
        if let Ok(mut devs) = host.output_devices() {
            if let Some(found) = devs.find(|d| {
                d.description()
                    .map(|desc| match_device_name(desc.name(), id))
                    .unwrap_or(false)
            }) {
                return Some(found);
            }
        }
    }
    host.default_output_device()
}

#[cfg(feature = "share-audio")]
fn build_typed_output<T>(
    device: &cpal::Device,
    cfg: cpal::StreamConfig,
    rb: Arc<SpscRing>,
) -> Result<cpal::Stream, String>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    use cpal::traits::DeviceTrait;
    let mut scratch = Vec::<f32>::new();
    device
        .build_output_stream(
            cfg,
            move |data: &mut [T], _| {
                let gain = current_gain();
                if scratch.len() != data.len() {
                    scratch.resize(data.len(), 0.0);
                }
                let popped = rb.pop_into(&mut scratch, gain);
                let lvl = if popped > 0 {
                    compute_rms_level(&scratch[..popped])
                } else {
                    0
                };
                LIVE_RX_LEVEL.store(lvl, Ordering::Relaxed);
                for (dst, &src) in data.iter_mut().zip(scratch.iter()) {
                    *dst = T::from_sample(src);
                }
            },
            |e| eprintln!("[share] audio output stream err: {e}"),
            None,
        )
        .map_err(|e| format!("build output stream: {e}"))
}

#[cfg(feature = "share-audio")]
fn open_output_stream_once(
    state: &ShareState,
    wanted_dev: Option<&str>,
) -> Result<(cpal::Stream, String), String> {
    use cpal::traits::{DeviceTrait, StreamTrait};
    let host = cpal::default_host();
    let device =
        find_output_device(&host, wanted_dev).ok_or_else(|| "no output audio device".to_string())?;
    let dev_name = device
        .description()
        .map(|d| d.name().to_string())
        .unwrap_or_else(|_| "Default output".to_string());
    let supported = device
        .default_output_config()
        .map_err(|e| format!("default output config: {e}"))?;
    let out_rate = supported.sample_rate();
    let out_ch = (supported.channels() as usize).max(1);
    let prime_samples = ((out_rate as usize * out_ch * 60) / 1000).max(64);
    ring().clear();
    ring().set_prime_threshold(prime_samples);
    if let Ok(mut guard) = resampler_slot().lock() {
        *guard = (
            out_rate,
            out_ch,
            LinearResampler::new(AUDIO_SAMPLE_RATE, out_rate, 2),
        );
    }
    let rb = ring().clone();
    let cfg = supported.config();
    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => build_typed_output::<f32>(&device, cfg, rb)?,
        cpal::SampleFormat::F64 => build_typed_output::<f64>(&device, cfg, rb)?,
        cpal::SampleFormat::I16 => build_typed_output::<i16>(&device, cfg, rb)?,
        cpal::SampleFormat::I24 => build_typed_output::<cpal::I24>(&device, cfg, rb)?,
        cpal::SampleFormat::I32 => build_typed_output::<i32>(&device, cfg, rb)?,
        cpal::SampleFormat::I8 => build_typed_output::<i8>(&device, cfg, rb)?,
        cpal::SampleFormat::I64 => build_typed_output::<i64>(&device, cfg, rb)?,
        cpal::SampleFormat::U8 => build_typed_output::<u8>(&device, cfg, rb)?,
        cpal::SampleFormat::U16 => build_typed_output::<u16>(&device, cfg, rb)?,
        cpal::SampleFormat::U24 => build_typed_output::<cpal::U24>(&device, cfg, rb)?,
        cpal::SampleFormat::U32 => build_typed_output::<u32>(&device, cfg, rb)?,
        cpal::SampleFormat::U64 => build_typed_output::<u64>(&device, cfg, rb)?,
        fmt => return Err(format!("unsupported output format: {fmt:?}")),
    };
    stream
        .play()
        .map_err(|e| format!("play output stream: {e}"))?;
    let label = format!("{dev_name} ({out_rate} Hz, {out_ch}ch)");
    if let Ok(mut inner) = state.lock() {
        inner.audio_last_error = None;
    }
    Ok((stream, label))
}

#[cfg(feature = "share-audio")]
fn run_output_worker(state: ShareState) {
    loop {
        let active_ok = !OUTPUT_STOPPED.load(Ordering::SeqCst)
            && state
                .lock()
                .map(|i| i.enabled && i.audio_config.enabled)
                .unwrap_or(false);
        if !active_ok {
            break;
        }
        let gen = OUTPUT_GEN.load(Ordering::SeqCst);
        let wanted = wanted_slot().lock().ok().and_then(|g| g.clone());
        match open_output_stream_once(&state, wanted.as_deref()) {
            Ok((stream, label)) => {
                set_active_output_device(label.clone());
                eprintln!("[share] audio output ready: {label}");
                while OUTPUT_GEN.load(Ordering::SeqCst) == gen
                    && !OUTPUT_STOPPED.load(Ordering::SeqCst)
                    && state
                        .lock()
                        .map(|i| i.enabled && i.audio_config.enabled)
                        .unwrap_or(false)
                {
                    std::thread::sleep(std::time::Duration::from_millis(50));
                }
                drop(stream);
            }
            Err(e) => {
                set_active_output_device(String::new());
                eprintln!("[share] audio output: {e}");
                if let Ok(mut inner) = state.lock() {
                    inner.audio_last_error = Some(format!("share audio output: {e}"));
                }
                std::thread::sleep(std::time::Duration::from_millis(1000));
            }
        }
    }
}

fn current_gain() -> f32 {
    if LIVE_OUTPUT_MUTED.load(Ordering::Relaxed) {
        return 0.0;
    }
    LIVE_OUTPUT_VOLUME.load(Ordering::Relaxed).min(100) as f32 / 100.0
}
