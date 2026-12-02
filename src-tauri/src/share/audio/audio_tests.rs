use super::codec::{mix_stereo_f32, to_stereo_f32, LinearResampler, OpusDecoderSession, OpusEncoderSession};
use super::ring::SpscRing;
use super::*;

#[test]
fn server_can_enable_audio_without_capture_sources() {
    let cfg = AudioConfig {
        enabled: true,
        share_system: false,
        share_mic: false,
        ..Default::default()
    };
    assert!(cfg.validate().is_ok(), "server receive only needs enabled=true");
    assert!(cfg.validate_capture().is_err(), "capture still requires a source");
    assert!(inbound_allowed(true, &cfg, ShareMode::Server));
    assert!(!inbound_allowed(true, &cfg, ShareMode::Client), "client receive requires bidirectional");
    let bidir = AudioConfig { bidirectional: true, ..cfg };
    assert!(inbound_allowed(true, &bidir, ShareMode::Client));
}

#[test]
fn stateful_opus_stereo_roundtrip_and_plc() {
    let mut enc = OpusEncoderSession::new(2, 96_000, true).expect("enc");
    let mut dec = OpusDecoderSession::new(2).expect("dec");
    let frame = vec![0.1f32; FRAME_SAMPLES_PER_CH * 2];
    for _ in 0..5 {
        let pkt = enc.encode(&frame).expect("encode");
        assert!(!pkt.is_empty());
        let back = dec.decode(&pkt).expect("decode");
        assert_eq!(back.len(), FRAME_SAMPLES_PER_CH * 2);
    }
    let plc = dec.decode_plc().expect("plc");
    assert_eq!(plc.len(), FRAME_SAMPLES_PER_CH * 2);
}

#[test]
fn linear_resampler_stitches_44100_to_48000_smoothly() {
    let mut r = LinearResampler::new(44_100, 48_000, 2);
    let in_chunk = vec![0.5f32; 441 * 2]; // 10ms @ 44.1kHz stereo
    let out1 = r.process(&in_chunk);
    let out2 = r.process(&in_chunk);
    let total_frames = (out1.len() + out2.len()) / 2;
    assert!((958..=962).contains(&total_frames), "20ms should yield ~960 frames, got {total_frames}");
    assert!(out1.iter().chain(out2.iter()).all(|s| (*s - 0.5).abs() < 0.01));
}

#[test]
fn ring_buffer_hysteresis_never_chops_until_true_underrun() {
    let rb = SpscRing::new(4096, 200);
    let mut out = vec![0.0f32; 50];
    // Below prime threshold -> silence
    assert_eq!(rb.push_slice(&[0.8; 150]), 150);
    assert_eq!(rb.pop_into(&mut out, 1.0), 0);
    assert!(out.iter().all(|&s| s == 0.0));

    // Cross prime threshold -> plays continuously even past threshold down to 0
    assert_eq!(rb.push_slice(&[0.8; 100]), 100); // total 250 >= 200
    assert_eq!(rb.pop_into(&mut out, 1.0), 50);
    assert!(out.iter().all(|&s| (s - 0.8).abs() < 0.001));
    // Now 200 left; pop 180 -> 20 left (< prime_threshold, STILL plays!)
    let mut big = vec![0.0f32; 180];
    assert_eq!(rb.pop_into(&mut big, 1.0), 180);
    assert!(big.iter().all(|&s| (s - 0.8).abs() < 0.001));
    let mut tail = vec![0.0f32; 20];
    assert_eq!(rb.pop_into(&mut tail, 1.0), 20);
    assert!(tail.iter().all(|&s| (s - 0.8).abs() < 0.001));
}

#[test]
fn stereo_conversion_and_mixing() {
    assert_eq!(to_stereo_f32(&[0.5, -0.5], 1), vec![0.5, 0.5, -0.5, -0.5]);
    let mixed = mix_stereo_f32(&[0.8, 0.8], &[0.8, -0.2]);
    assert!((mixed[0] - 1.0).abs() < 1e-6);
    assert!((mixed[1] - 0.6).abs() < 1e-6);
}

#[test]
fn match_device_name_is_exact_not_loose_substring() {
    assert_eq!(extract_device_name("Wasapi/Speakers (Realtek)/out"), "Speakers (Realtek)");
    assert!(match_device_name("Speakers (Realtek)", "Wasapi/Speakers (Realtek)/out"));
    assert!(!match_device_name("Speakers (Realtek USB)", "Wasapi/Speakers (Realtek)/out"));
    assert_eq!(compute_rms_level(&[0.0; 16]), 0);
    assert!(compute_rms_level(&[0.5; 16]) > 70);
}

#[test]
fn ring_dynamic_prime_threshold_adjusts_for_multichannel() {
    let rb = SpscRing::new(4096, 100);
    rb.set_prime_threshold(300);
    let mut out = vec![0.0f32; 50];
    assert_eq!(rb.push_slice(&[0.4; 200]), 200);
    assert_eq!(rb.pop_into(&mut out, 1.0), 0);
    assert_eq!(rb.push_slice(&[0.4; 150]), 150);
    assert_eq!(rb.pop_into(&mut out, 1.0), 50);
}

#[test]
fn audio_config_defaults_mute_local_output_and_detects_virtual_devices() {
    assert!(AudioConfig::default().mute_local_output);
    let legacy: AudioConfig = serde_json::from_str(r#"{"enabled":true}"#).expect("legacy json");
    assert!(legacy.mute_local_output);
    assert!(is_virtual_audio_device_name("CABLE Input (VB-Audio Virtual Cable)"));
    assert!(is_virtual_audio_device_name("VoiceMeeter Input"));
    assert!(!is_virtual_audio_device_name("Speakers (Realtek(R) Audio)"));
}

#[cfg(windows)]
#[test]
fn win_process_loopback_opens_and_stops_cleanly() {
    let cap = win_loopback::WinProcessLoopbackCapture::open_excluding_self();
    assert!(
        cap.is_ok(),
        "Windows process loopback should initialize on Windows 10/11 20348+: {:?}",
        cap.err()
    );
}

#[cfg(windows)]
#[test]
fn win_enumerates_active_render_endpoints() {
    let res = win_loopback::count_active_render_endpoints();
    assert!(
        res.is_ok(),
        "IMMDeviceEnumerator should list active Windows render endpoints: {:?}",
        res.err()
    );
}
