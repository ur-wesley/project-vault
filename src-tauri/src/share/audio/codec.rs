//! Persistent stateful Opus encoder/decoder (with PLC), linear
//! interpolation resampler with persistent fractional phase state (zero
//! double-resampling of remainders), and stereo mixing helpers.

use crate::error::{codes, StableError};
use super::{AUDIO_SAMPLE_RATE, FRAME_SAMPLES_PER_CH, MAX_PACKET_BYTES};

/// Stateful linear interpolation resampler for interleaved `f32` audio
/// (`channels` interleaved samples per frame). Holds fractional `phase` and
/// `prev_frame` across chunk boundaries so chunks stitch seamlessly.
pub struct LinearResampler {
    from_rate: u32,
    to_rate: u32,
    channels: usize,
    phase: f64,
    prev_frame: Vec<f32>,
    has_prev: bool,
}

impl LinearResampler {
    pub fn new(from_rate: u32, to_rate: u32, channels: usize) -> Self {
        let ch = channels.max(1);
        Self {
            from_rate: from_rate.max(1),
            to_rate: to_rate.max(1),
            channels: ch,
            phase: 0.0,
            prev_frame: vec![0.0; ch],
            has_prev: false,
        }
    }

    pub fn process(&mut self, input: &[f32]) -> Vec<f32> {
        let ch = self.channels;
        let in_frames = input.len() / ch;
        if in_frames == 0 {
            return Vec::new();
        }
        if self.from_rate == self.to_rate {
            return input[..in_frames * ch].to_vec();
        }
        let step = self.from_rate as f64 / self.to_rate as f64;
        let est_out = ((in_frames as f64 / step).ceil() as usize + 2) * ch;
        let mut out = Vec::with_capacity(est_out);

        while self.phase < in_frames as f64 {
            let idx = self.phase.floor() as isize;
            let frac = (self.phase - idx as f64) as f32;
            for c in 0..ch {
                let s0 = if idx < 0 {
                    if self.has_prev {
                        self.prev_frame[c]
                    } else {
                        input[c]
                    }
                } else {
                    input[idx as usize * ch + c]
                };
                let next_idx = idx + 1;
                let s1 = if (next_idx as usize) < in_frames {
                    input[next_idx as usize * ch + c]
                } else {
                    input[(in_frames - 1) * ch + c]
                };
                out.push(s0 + (s1 - s0) * frac);
            }
            self.phase += step;
        }
        self.phase -= in_frames as f64;
        let last_start = (in_frames - 1) * ch;
        self.prev_frame.copy_from_slice(&input[last_start..last_start + ch]);
        self.has_prev = true;
        out
    }
}

/// Convert interleaved `f32` audio with `src_ch` channels to interleaved stereo (`2` channels).
pub fn to_stereo_f32(input: &[f32], src_ch: usize) -> Vec<f32> {
    if src_ch == 0 || input.is_empty() {
        return Vec::new();
    }
    if src_ch == 2 {
        return input.to_vec();
    }
    let frames = input.len() / src_ch;
    let mut out = Vec::with_capacity(frames * 2);
    if src_ch == 1 {
        for &s in &input[..frames] {
            out.push(s);
            out.push(s);
        }
    } else {
        for frame in input.chunks_exact(src_ch) {
            out.push(frame[0]);
            out.push(frame[1]);
        }
    }
    out
}

/// Convert interleaved stereo `f32` audio (`2` channels) to `dst_ch` channels.
pub fn stereo_to_channels_f32(stereo: &[f32], dst_ch: usize) -> Vec<f32> {
    let frames = stereo.len() / 2;
    if dst_ch == 2 {
        return stereo.to_vec();
    }
    if dst_ch == 1 {
        let mut out = Vec::with_capacity(frames);
        for f in stereo.as_chunks::<2>().0 {
            out.push((f[0] + f[1]) * 0.5);
        }
        return out;
    }
    let mut out = Vec::with_capacity(frames * dst_ch);
    for f in stereo.as_chunks::<2>().0 {
        out.push(f[0]);
        out.push(f[1]);
        out.resize(out.len() + dst_ch.saturating_sub(2), 0.0);
    }
    out
}

/// Mix two interleaved stereo `f32` slices with soft clipping (tanh-like / clamp).
pub fn mix_stereo_f32(a: &[f32], b: &[f32]) -> Vec<f32> {
    let len = a.len().max(b.len());
    let mut out = Vec::with_capacity(len);
    for i in 0..len {
        let sum = a.get(i).copied().unwrap_or(0.0) + b.get(i).copied().unwrap_or(0.0);
        out.push(sum.clamp(-1.0, 1.0));
    }
    out
}

pub struct OpusEncoderSession {
    #[cfg(feature = "share-audio")]
    enc: opus::Encoder,
    channels: u8,
}

impl OpusEncoderSession {
    pub fn new(channels: u8, bitrate: i32, music_mode: bool) -> Result<Self, StableError> {
        #[cfg(feature = "share-audio")]
        {
            let ch = if channels == 1 {
                opus::Channels::Mono
            } else {
                opus::Channels::Stereo
            };
            let app = if music_mode {
                opus::Application::Audio
            } else {
                opus::Application::Voip
            };
            let mut enc = opus::Encoder::new(AUDIO_SAMPLE_RATE, ch, app)
                .map_err(|e| StableError::new(codes::INTERNAL, format!("opus encoder: {e}")))?;
            enc.set_bitrate(opus::Bitrate::Bits(bitrate))
                .map_err(|e| StableError::new(codes::INTERNAL, format!("opus bitrate: {e}")))?;
            let _ = enc.set_inband_fec(true);
            let _ = enc.set_packet_loss_perc(5);
            Ok(Self {
                enc,
                channels: if channels == 1 { 1 } else { 2 },
            })
        }
        #[cfg(not(feature = "share-audio"))]
        {
            let _ = (channels, bitrate, music_mode);
            Err(StableError::new(
                codes::INTERNAL,
                "share audio: disabled in this build",
            ))
        }
    }

    pub fn encode(&mut self, pcm: &[f32]) -> Result<Vec<u8>, StableError> {
        #[cfg(feature = "share-audio")]
        {
            let want = FRAME_SAMPLES_PER_CH * usize::from(self.channels);
            if pcm.len() != want {
                return Err(StableError::new(
                    codes::INTERNAL,
                    format!("share audio encode: expected {want} samples, got {}", pcm.len()),
                ));
            }
            let mut out = vec![0u8; MAX_PACKET_BYTES];
            let len = self
                .enc
                .encode_float(pcm, &mut out)
                .map_err(|e| StableError::new(codes::INTERNAL, format!("opus encode: {e}")))?;
            out.truncate(len);
            Ok(out)
        }
        #[cfg(not(feature = "share-audio"))]
        {
            let _ = pcm;
            Err(StableError::new(codes::INTERNAL, "share audio disabled"))
        }
    }
}

pub struct OpusDecoderSession {
    #[cfg(feature = "share-audio")]
    dec: opus::Decoder,
    channels: u8,
}

impl OpusDecoderSession {
    pub fn new(channels: u8) -> Result<Self, StableError> {
        #[cfg(feature = "share-audio")]
        {
            let ch = if channels == 1 {
                opus::Channels::Mono
            } else {
                opus::Channels::Stereo
            };
            let dec = opus::Decoder::new(AUDIO_SAMPLE_RATE, ch)
                .map_err(|e| StableError::new(codes::INTERNAL, format!("opus decoder: {e}")))?;
            Ok(Self {
                dec,
                channels: if channels == 1 { 1 } else { 2 },
            })
        }
        #[cfg(not(feature = "share-audio"))]
        {
            let _ = channels;
            Err(StableError::new(codes::INTERNAL, "share audio disabled"))
        }
    }

    pub fn channels(&self) -> u8 {
        self.channels
    }

    pub fn decode(&mut self, bytes: &[u8]) -> Result<Vec<f32>, StableError> {
        #[cfg(feature = "share-audio")]
        {
            if bytes.is_empty() || bytes.len() > MAX_PACKET_BYTES {
                return Err(StableError::new(codes::INTERNAL, "bad opus packet length"));
            }
            let ch = usize::from(self.channels);
            let mut pcm = vec![0.0f32; FRAME_SAMPLES_PER_CH * 6 * ch];
            let frames = self
                .dec
                .decode_float(bytes, &mut pcm, false)
                .map_err(|e| StableError::new(codes::INTERNAL, format!("opus decode: {e}")))?;
            pcm.truncate(frames * ch);
            Ok(pcm)
        }
        #[cfg(not(feature = "share-audio"))]
        {
            let _ = bytes;
            Err(StableError::new(codes::INTERNAL, "share audio disabled"))
        }
    }

    /// Generate one 20 ms Packet Loss Concealment (PLC) frame.
    pub fn decode_plc(&mut self) -> Result<Vec<f32>, StableError> {
        #[cfg(feature = "share-audio")]
        {
            let ch = usize::from(self.channels);
            let mut pcm = vec![0.0f32; FRAME_SAMPLES_PER_CH * ch];
            let frames = self
                .dec
                .decode_float(&[], &mut pcm, false)
                .map_err(|e| StableError::new(codes::INTERNAL, format!("opus plc: {e}")))?;
            pcm.truncate(frames * ch);
            Ok(pcm)
        }
        #[cfg(not(feature = "share-audio"))]
        {
            Err(StableError::new(codes::INTERNAL, "share audio disabled"))
        }
    }
}
