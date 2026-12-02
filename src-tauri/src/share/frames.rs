//! Length-prefixed JSON frames for Vault Share (extracted from `net.rs`
//! to keep that module under the file budget).
//!
//! Wire format: 4-byte big-endian length + JSON body, 4 MiB cap.

use crate::error::{codes, StableError};

pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;

/// True when a frame-read failure is just the peer going away without the
/// TLS `close_notify` alert: a one-shot sender that dropped TCP after its
/// frame, or a pairing cancelled/expired on the other side. Matches rustls'
/// `UnexpectedEof` text and the `close_notify` hint, case-insensitively.
pub fn is_peer_closed_msg(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("close_notify") || m.contains("unexpectedeof") || m.contains("peer closed")
}

/// Friendly replacement for an abrupt-close read failure: no `docs.rs`
/// link, no rustls internals — just what happened and what to do.
pub fn friendly_peer_closed() -> StableError {
    StableError::new(
        codes::INTERNAL,
        "share connection closed by the other device before the reply arrived (if pairing, start pairing again on both devices)",
    )
}

/// Best-effort TLS `close_notify`: call after the last frame on a
/// connection the peer may still read, so its next read sees a clean close
/// instead of `UnexpectedEof`. Errors are ignored (the peer may be gone).
pub async fn shutdown_stream<S>(stream: &mut S)
where
    S: tokio::io::AsyncWrite + Unpin,
{
    use tokio::io::AsyncWriteExt;
    let _ = stream.shutdown().await;
}

/// Read one length-prefixed JSON frame (4-byte BE length, 4 MiB cap).
pub async fn read_frame<S>(stream: &mut S) -> Result<serde_json::Value, StableError>
where
    S: tokio::io::AsyncRead + Unpin,
{
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    let mut len_buf = [0u8; 4];
    use tokio::io::AsyncReadExt;
    stream
        .read_exact(&mut len_buf)
        .await
        .map_err(|e| {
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
    stream
        .read_exact(&mut buf)
        .await
        .map_err(|e| {
            let raw = e.to_string();
            if is_peer_closed_msg(&raw) {
                friendly_peer_closed()
            } else {
                fail(format!("share frame body: {}", raw))
            }
        })?;
    serde_json::from_slice(&buf).map_err(|e| fail(format!("share frame json: {}", e)))
}

/// Write one length-prefixed JSON frame.
pub async fn write_frame<S>(stream: &mut S, value: &serde_json::Value) -> Result<(), StableError>
where
    S: tokio::io::AsyncWrite + Unpin,
{
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    let bytes =
        serde_json::to_vec(value).map_err(|e| fail(format!("share frame encode: {}", e)))?;
    if bytes.len() > MAX_FRAME_BYTES {
        return Err(fail(format!("share frame: too large {}", bytes.len())));
    }
    use tokio::io::AsyncWriteExt;
    stream
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .await
        .map_err(|e| fail(format!("share frame write: {}", e)))?;
    stream
        .write_all(&bytes)
        .await
        .map_err(|e| fail(format!("share frame write: {}", e)))?;
    stream
        .flush()
        .await
        .map_err(|e| fail(format!("share frame flush: {}", e)))?;
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share::input::InputEvent;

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
                sequenced_frame(3, &InputEvent::Enter { peer: "c".to_string() }),
                sequenced_frame(4, &InputEvent::MouseRel { dx: 2, dy: 0 }),
                {"seq": 5},
            ],
        });
        assert_eq!(
            parse_channel_batch(&frame),
            vec![
                (3, InputEvent::Enter { peer: "c".to_string() }),
                (4, InputEvent::MouseRel { dx: 2, dy: 0 }),
            ],
            "malformed entries skip, order kept (keys FIFO)"
        );
        let legacy = serde_json::json!({
            "kind": "batch",
            "events": [InputEvent::KeyDown { keycode: 65, text: String::new() }],
        });
        assert_eq!(
            parse_channel_batch(&legacy),
            vec![(0, InputEvent::KeyDown { keycode: 65, text: String::new() })],
            "old-server batches apply as unsequenced"
        );
        assert!(parse_channel_batch(&serde_json::json!({"kind": "batch"})).is_empty());
    }
}

/// String field of a JSON frame, `""` when absent.
pub fn frame_field(frame: &serde_json::Value, key: &str) -> String {
    frame
        .get(key)
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// Persistent client-to-server channel (one TLS session per client,
/// multiplexing poll/batch/heartbeat): one handshake per session instead of
/// ~30 per second, sequence numbers per frame, resend-until-applied-ack for
/// ownership flips. Legacy one-shot peers keep using `poll`/`batch` with
/// `events`; channel batches carry `frames` (`{seq, event}`).
///
/// Wire kinds: `channel-hello` (client opens the session), `channel-poll`
/// (client fetch + ack, also the reconnect sync), `channel-heartbeat` (both
/// directions; client->server carries the applied `ack`), `channel-batch`
/// (server frames), `channel-ack` (client standalone applied-ack, sent right
/// after an applied batch so the server confirms Away without waiting for
/// the next heartbeat).
pub const CHANNEL_HEARTBEAT_MS: u64 = 1_000;
/// Session dies after this long with no peer frame (heartbeats cover idle):
/// fast failover to reconnect, far below the 9 s pairing peer timeout.
pub const CHANNEL_IDLE_TIMEOUT_MS: i64 = 5_000;
/// Ownership flip (Enter/Leave) with no applied-ack past this age rolls the
/// optimistic claim back (see `reverse::channel_enter_overdue`): the way out
/// of a session must be instant, never a freeze on a lost batch.
pub const CHANNEL_ACK_TIMEOUT_MS: i64 = 3_000;
/// Bound per channel batch (same scale as `reverse::OUTBOX_CAP`).
pub const CHANNEL_MAX_BATCH: usize = 64;
/// A peer that answers no channel frame (older server build) falls back to
/// legacy 30 Hz polls; the channel upgrade is retried after this.
pub const CHANNEL_UPGRADE_RETRY_MS: i64 = 30_000;

/// True for the persistent-channel kinds (open + in-session frames).
pub fn is_channel_kind(kind: &str) -> bool {
    matches!(
        kind,
        "channel-hello" | "channel-poll" | "channel-batch" | "channel-heartbeat" | "channel-ack"
    )
}

/// Sequence number of one channel frame (`0` = legacy unsequenced event,
/// never acked, never resent).
pub fn frame_seq(frame: &serde_json::Value) -> u64 {
    frame.get("seq").and_then(|v| v.as_u64()).unwrap_or(0)
}

/// Highest contiguously applied sequence the sender acks (`0` = nothing new).
pub fn frame_ack(frame: &serde_json::Value) -> u64 {
    frame.get("ack").and_then(|v| v.as_u64()).unwrap_or(0)
}

/// One sequenced batch entry: `{seq, event}`.
pub fn sequenced_frame(seq: u64, ev: &crate::share::input::InputEvent) -> serde_json::Value {
    serde_json::json!({ "seq": seq, "event": ev })
}

/// Parse a server batch into `(seq, event)` pairs. Prefers sequenced
/// `frames`; falls back to legacy `events` (each seq `0`: applied, never
/// acked) so a new client still applies old-server batches. Malformed
/// entries are skipped — peer input never panics.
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
                    .filter_map(|raw| serde_json::from_value::<crate::share::input::InputEvent>(raw.clone()).ok().map(|ev| (0, ev)))
                    .take(CHANNEL_MAX_BATCH)
                    .collect()
            })
            .unwrap_or_default()
    }
}
