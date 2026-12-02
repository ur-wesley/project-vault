//! Length-prefixed JSON & binary frames for Vault Share.
//!
//! Wire format: 4-byte big-endian length + body, 4 MiB cap.
//! - If body[0] == b'{': JSON control frame (back-compat with v1).
//! - If body[0] == 0x01: Compact binary audio packet:
//!   [0] tag=0x01 | [1..5] seq: u32 BE | [5..9] ts_ms: u32 BE | [9] channels: u8 | [10..] opus bytes

use crate::error::{codes, StableError};

pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
pub const BINARY_AUDIO_TAG: u8 = 0x01;
pub const BINARY_AUDIO_HEADER_LEN: usize = 10;

/// Decoded wire frame (JSON control or compact binary audio packet).
#[derive(Clone, Debug)]
pub enum WireFrame {
    Json(serde_json::Value),
    AudioPacket {
        seq: u32,
        ts_ms: u32,
        channels: u8,
        opus: Vec<u8>,
    },
}

pub fn is_peer_closed_msg(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("close_notify") || m.contains("unexpectedeof") || m.contains("peer closed")
}

pub fn friendly_peer_closed() -> StableError {
    StableError::new(
        codes::INTERNAL,
        "share connection closed by the other device before the reply arrived (if pairing, start pairing again on both devices)",
    )
}

pub async fn shutdown_stream<S>(stream: &mut S)
where
    S: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;
    let _ = stream.shutdown().await;
}

/// Read one raw length-prefixed payload (4-byte BE length, 4 MiB cap).
pub async fn read_raw_frame<S>(stream: &mut S) -> Result<Vec<u8>, StableError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    let mut len_buf = [0u8; 4];
    use tokio::io::AsyncReadExt;
    stream.read_exact(&mut len_buf).await.map_err(|e| {
        let raw = e.to_string();
        if is_peer_closed_msg(&raw) {
            friendly_peer_closed()
        } else {
            fail(format!("share frame header: {}", raw))
        }
    })?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 || len > MAX_FRAME_BYTES {
        return Err(fail(format!("share frame: bad length {}", len)));
    }
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await.map_err(|e| {
        let raw = e.to_string();
        if is_peer_closed_msg(&raw) {
            friendly_peer_closed()
        } else {
            fail(format!("share frame body: {}", raw))
        }
    })?;
    Ok(buf)
}

/// Write one raw length-prefixed payload.
pub async fn write_raw_frame<S>(stream: &mut S, bytes: &[u8]) -> Result<(), StableError>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    if bytes.is_empty() || bytes.len() > MAX_FRAME_BYTES {
        return Err(fail(format!("share frame: bad length {}", bytes.len())));
    }
    use tokio::io::AsyncWriteExt;
    stream
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await
        .map_err(|e| fail(format!("share frame write: {}", e)))?;
    stream
        .write_all(bytes)
        .await
        .map_err(|e| fail(format!("share frame write: {}", e)))?;
    stream
        .flush()
        .await
        .map_err(|e| fail(format!("share frame flush: {}", e)))?;
    Ok(())
}

/// Read one wire frame (JSON or binary audio packet).
pub async fn read_wire_frame<S>(stream: &mut S) -> Result<WireFrame, StableError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let buf = read_raw_frame(stream).await?;
    decode_wire_frame(&buf)
}

pub fn decode_wire_frame(buf: &[u8]) -> Result<WireFrame, StableError> {
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    if buf.first() == Some(&BINARY_AUDIO_TAG) {
        if buf.len() <= BINARY_AUDIO_HEADER_LEN {
            return Err(fail("share audio binary frame too short".to_string()));
        }
        let seq = u32::from_be_bytes([buf[1], buf[2], buf[3], buf[4]]);
        let ts_ms = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]);
        let channels = buf[9];
        let opus = buf[BINARY_AUDIO_HEADER_LEN..].to_vec();
        return Ok(WireFrame::AudioPacket {
            seq,
            ts_ms,
            channels,
            opus,
        });
    }
    let val =
        serde_json::from_slice(buf).map_err(|e| fail(format!("share frame json: {}", e)))?;
    Ok(WireFrame::Json(val))
}

/// Encode and write one compact binary audio packet.
pub async fn write_audio_packet<S>(
    stream: &mut S,
    seq: u32,
    ts_ms: u32,
    channels: u8,
    opus: &[u8],
) -> Result<(), StableError>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    let mut buf = Vec::with_capacity(BINARY_AUDIO_HEADER_LEN + opus.len());
    buf.push(BINARY_AUDIO_TAG);
    buf.extend_from_slice(&seq.to_be_bytes());
    buf.extend_from_slice(&ts_ms.to_be_bytes());
    buf.push(channels);
    buf.extend_from_slice(opus);
    write_raw_frame(stream, &buf).await
}

/// Read one length-prefixed JSON frame.
pub async fn read_frame<S>(stream: &mut S) -> Result<serde_json::Value, StableError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let buf = read_raw_frame(stream).await?;
    serde_json::from_slice(&buf)
        .map_err(|e| StableError::new(codes::INTERNAL, format!("share frame json: {}", e)))
}

/// Write one length-prefixed JSON frame.
pub async fn write_frame<S>(stream: &mut S, value: &serde_json::Value) -> Result<(), StableError>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    let bytes = serde_json::to_vec(value)
        .map_err(|e| StableError::new(codes::INTERNAL, format!("share frame encode: {}", e)))?;
    write_raw_frame(stream, &bytes).await
}

/// Read one frame with the peer timeout (pairing flows).
pub async fn read_frame_timeout<S>(stream: &mut S) -> Result<serde_json::Value, StableError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    tokio::time::timeout(
        std::time::Duration::from_secs(crate::share::net::PEER_TIMEOUT_SECS),
        read_frame(stream),
    )
    .await
    .map_err(|_| StableError::new(codes::INTERNAL, "share pairing: timed out"))?
}

pub fn frame_field(frame: &serde_json::Value, key: &str) -> String {
    frame
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

pub const CHANNEL_HEARTBEAT_MS: u64 = 1_000;
pub const CHANNEL_IDLE_TIMEOUT_MS: i64 = 5_000;
pub const CHANNEL_ACK_TIMEOUT_MS: i64 = 3_000;
pub const CHANNEL_MAX_BATCH: usize = 64;
pub const CHANNEL_UPGRADE_RETRY_MS: i64 = 30_000;

pub fn is_channel_kind(kind: &str) -> bool {
    matches!(
        kind,
        "channel-hello" | "channel-poll" | "channel-batch" | "channel-heartbeat" | "channel-ack"
    )
}

pub fn frame_seq(frame: &serde_json::Value) -> u64 {
    frame.get("seq").and_then(|v| v.as_u64()).unwrap_or(0)
}

pub fn frame_ack(frame: &serde_json::Value) -> u64 {
    frame.get("ack").and_then(|v| v.as_u64()).unwrap_or(0)
}

pub fn sequenced_frame(seq: u64, ev: &crate::share::input::InputEvent) -> serde_json::Value {
    serde_json::json!({ "seq": seq, "event": ev })
}

pub fn parse_channel_batch(frame: &serde_json::Value) -> Vec<(u64, crate::share::input::InputEvent)> {
    if let Some(frames) = frame.get("frames").and_then(|v| v.as_array()) {
        frames
            .iter()
            .filter_map(|entry| {
                let seq = entry.get("seq").and_then(|v| v.as_u64()).unwrap_or(0);
                entry
                    .get("event")
                    .cloned()
                    .and_then(|raw| serde_json::from_value(raw).ok())
                    .map(|ev| (seq, ev))
            })
            .take(CHANNEL_MAX_BATCH)
            .collect()
    } else {
        frame
            .get("events")
            .and_then(|v| v.as_array())
            .map(|events| {
                events
                    .iter()
                    .filter_map(|raw| {
                        serde_json::from_value::<crate::share::input::InputEvent>(raw.clone())
                            .ok()
                            .map(|ev| (0, ev))
                    })
                    .take(CHANNEL_MAX_BATCH)
                    .collect()
            })
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share::input::InputEvent;

    #[test]
    fn binary_audio_wire_frame_roundtrips() {
        let mut buf = Vec::new();
        buf.push(BINARY_AUDIO_TAG);
        buf.extend_from_slice(&42u32.to_be_bytes());
        buf.extend_from_slice(&12345u32.to_be_bytes());
        buf.push(2);
        buf.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        match decode_wire_frame(&buf).expect("decode binary") {
            WireFrame::AudioPacket { seq, ts_ms, channels, opus } => {
                assert_eq!(seq, 42);
                assert_eq!(ts_ms, 12345);
                assert_eq!(channels, 2);
                assert_eq!(opus, vec![0xAA, 0xBB, 0xCC]);
            }
            _ => panic!("expected AudioPacket"),
        }
        let json = br#"{"kind":"ping"}"#;
        assert!(matches!(decode_wire_frame(json).expect("decode json"), WireFrame::Json(_)));
    }

    #[test]
    fn channel_kinds_classified_legacy_not() {
        for kind in ["channel-hello", "channel-poll", "channel-batch", "channel-heartbeat", "channel-ack"] {
            assert!(is_channel_kind(kind), "{kind} is a channel frame");
        }
        for kind in ["poll", "batch", "hello", "calv", "input", "pair-ca", ""] {
            assert!(!is_channel_kind(kind), "{kind} is not a channel frame");
        }
    }

    #[test]
    fn seq_and_ack_default_zero() {
        let bare = serde_json::json!({"kind": "channel-batch"});
        assert_eq!(frame_seq(&bare), 0);
        assert_eq!(frame_ack(&bare), 0);
        let acked = serde_json::json!({"kind": "channel-ack", "ack": 41});
        assert_eq!(frame_ack(&acked), 41);
        assert_eq!(frame_seq(&sequenced_frame(7, &InputEvent::MouseRel { dx: 1, dy: 2 })), 7);
    }

    #[test]
    fn sequenced_batch_roundtrips_and_legacy_events_fall_back() {
        let frame = serde_json::json!({
            "kind": "channel-batch",
            "frames": [
                sequenced_frame(3, &InputEvent::Enter { peer: "c".to_string(), edge: None }),
                sequenced_frame(4, &InputEvent::MouseRel { dx: 2, dy: 0 }),
                {"seq": 5},
            ],
        });
        assert_eq!(
            parse_channel_batch(&frame),
            vec![
                (3, InputEvent::Enter { peer: "c".to_string(), edge: None }),
                (4, InputEvent::MouseRel { dx: 2, dy: 0 }),
            ]
        );
        let legacy = serde_json::json!({
            "kind": "batch",
            "events": [InputEvent::KeyDown { keycode: 65, text: String::new(), hid: 0, scancode: 0, extended: false }],
        });
        assert_eq!(
            parse_channel_batch(&legacy),
            vec![(0, InputEvent::KeyDown { keycode: 65, text: String::new(), hid: 0, scancode: 0, extended: false })]
        );
        assert!(parse_channel_batch(&serde_json::json!({"kind": "batch"})).is_empty());
    }
}
