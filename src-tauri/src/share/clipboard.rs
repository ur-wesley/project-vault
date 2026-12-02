//! Clipboard sync for Vault Share: text/image payloads with sequence
//! numbers for loop suppression.
//!
//! Flow is manual for v1: the sender calls `read_local` (or the
//! `share_push_clipboard` command, which reads + sends) and the receiver
//! applies the frame inside `net::handle_peer` via [`apply_remote`].
//! `seq` is a per-sender monotonic counter; the receiver drops any frame
//! with `seq <= last_applied_seq` so an echo or duplicate never loops
//! back into the OS clipboard.
//!
//! TODO (auto-sync): spawn a 500 ms fingerprint poller (text hash or
//! image hash + dimensions) on the Server side that calls
//! `read_local` + `send_clipboard` when `clipboard_enabled` and the
//! fingerprint changes. Keep the watcher behind the same
//! `ignore_next_change`-style guard the history watcher uses so a
//! just-applied remote payload never re-broadcasts.

use serde::{Deserialize, Serialize};

use crate::error::{codes, StableError};
use crate::share::state::ShareState;

/// Hard cap for one clipboard payload (raw bytes, before base64).
pub const MAX_CLIPBOARD_BYTES: usize = 10 * 1024 * 1024;

/// Clippy-friendly polling interval for the future auto-sync watcher.
pub const CLIPBOARD_POLL_MS: u64 = 500;

/// Text or image clipboard content.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClipboardKind {
    #[default]
    Text,
    Image,
}

/// One clipboard frame crossing the share link.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardPayload {
    pub kind: ClipboardKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Base64-encoded RGBA bytes for images.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Per-sender monotonic counter; receiver drops `seq <= last_applied`.
    #[serde(default)]
    pub seq: u64,
    /// Sender fingerprint (device identity); used for loop attribution.
    #[serde(default)]
    pub origin_id: String,
}

impl ClipboardPayload {
    pub fn text(content: String, seq: u64, origin_id: String) -> Self {
        Self {
            kind: ClipboardKind::Text,
            text: Some(content),
            image_b64: None,
            width: None,
            height: None,
            seq,
            origin_id,
        }
    }

    pub fn image(b64: String, width: u32, height: u32, seq: u64, origin_id: String) -> Self {
        Self {
            kind: ClipboardKind::Image,
            text: None,
            image_b64: Some(b64),
            width: Some(width),
            height: Some(height),
            seq,
            origin_id,
        }
    }
}

/// Read the OS clipboard: text first, else image. Returns `None` when the
/// clipboard is empty or holds an unsupported kind. Oversized payloads
/// (>10 MiB raw) are rejected with an error.
pub fn read_local() -> Result<Option<ClipboardPayload>, StableError> {
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    let mut clipboard = arboard::Clipboard::new()
        .map_err(|e| fail(format!("share clipboard: open failed: {e}")))?;

    if let Ok(text) = clipboard.get().text() {
        if text.is_empty() {
            return Ok(None);
        }
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Err(fail(format!(
                "share clipboard: text too large ({} bytes)",
                text.len()
            )));
        }
        return Ok(Some(ClipboardPayload {
            kind: ClipboardKind::Text,
            text: Some(text),
            image_b64: None,
            width: None,
            height: None,
            seq: 0,
            origin_id: String::new(),
        }));
    }

    match clipboard.get().image() {
        Ok(img) => {
            if img.bytes.is_empty() || img.width == 0 || img.height == 0 {
                return Ok(None);
            }
            if img.bytes.len() > MAX_CLIPBOARD_BYTES {
                return Err(fail(format!(
                    "share clipboard: image too large ({} bytes)",
                    img.bytes.len()
                )));
            }
            let width = u32::try_from(img.width).unwrap_or(u32::MAX);
            let height = u32::try_from(img.height).unwrap_or(u32::MAX);
            Ok(Some(ClipboardPayload {
                kind: ClipboardKind::Image,
                text: None,
                image_b64: Some(b64_encode(&img.bytes)),
                width: Some(width),
                height: Some(height),
                seq: 0,
                origin_id: String::new(),
            }))
        }
        Err(_) => Ok(None),
    }
}

/// Apply a remote payload to the OS clipboard. Returns `true` when the
/// clipboard was written, `false` when the frame was skipped (disabled,
/// stale `seq`, or empty). Stale/duplicate suppression (`seq <=
/// last_applied_seq`) is what breaks echo loops: our own push bumps
/// `last_applied_seq`, so a peer echoing it back is dropped.
pub fn apply_remote(state: &ShareState, payload: &ClipboardPayload) -> Result<bool, StableError> {
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    let (enabled, stale) = {
        let inner = state.lock()?;
        let enabled = inner.conditions.clipboard_enabled;
        let stale = payload.seq != 0 && payload.seq <= inner.last_applied_seq;
        (enabled, stale)
    };
    if !enabled || stale {
        return Ok(false);
    }

    match payload.kind {
        ClipboardKind::Text => {
            let text = payload.text.clone().unwrap_or_default();
            if text.is_empty() {
                return Ok(false);
            }
            if text.len() > MAX_CLIPBOARD_BYTES {
                return Err(fail(format!(
                    "share clipboard: remote text too large ({} bytes)",
                    text.len()
                )));
            }
            let mut clipboard = arboard::Clipboard::new()
                .map_err(|e| fail(format!("share clipboard: open failed: {e}")))?;
            clipboard
                .set()
                .text(text)
                .map_err(|e| fail(format!("share clipboard: set text failed: {e}")))?;
        }
        ClipboardKind::Image => {
            let b64 = payload.image_b64.clone().unwrap_or_default();
            if b64.is_empty() {
                return Ok(false);
            }
            let bytes = b64_decode(&b64)
                .map_err(|e| fail(format!("share clipboard: bad image base64: {e}")))?;
            if bytes.len() > MAX_CLIPBOARD_BYTES {
                return Err(fail(format!(
                    "share clipboard: remote image too large ({} bytes)",
                    bytes.len()
                )));
            }
            let width = payload.width.unwrap_or(0) as usize;
            let height = payload.height.unwrap_or(0) as usize;
            if width == 0 || height == 0 || bytes.is_empty() {
                return Ok(false);
            }
            let img = arboard::ImageData {
                width,
                height,
                bytes: bytes.into(),
            };
            let mut clipboard = arboard::Clipboard::new()
                .map_err(|e| fail(format!("share clipboard: open failed: {e}")))?;
            clipboard
                .set()
                .image(img)
                .map_err(|e| fail(format!("share clipboard: set image failed: {e}")))?;
        }
    }

    if let Ok(mut inner) = state.lock() {
        if payload.seq > inner.last_applied_seq {
            inner.last_applied_seq = payload.seq;
        }
    }
    Ok(true)
}

/// Bump and return the next outbound sequence number.
pub fn next_seq(state: &ShareState) -> Result<u64, StableError> {
    let mut inner = state.lock()?;
    inner.clipboard_seq = inner.clipboard_seq.saturating_add(1);
    Ok(inner.clipboard_seq)
}

/// Content fingerprint for the future auto-sync poller: `text:<sha256>` or
/// `image:<sha256>:WxH`, `None` when the clipboard holds nothing syncable.
pub fn payload_fingerprint(payload: &ClipboardPayload) -> Option<String> {
    use sha2::{Digest, Sha256};
    match payload.kind {
        ClipboardKind::Text => {
            let text = payload.text.as_deref().unwrap_or("");
            if text.is_empty() {
                return None;
            }
            let digest = Sha256::digest(text.as_bytes());
            Some(format!("text:{digest:x}"))
        }
        ClipboardKind::Image => {
            let b64 = payload.image_b64.as_deref().unwrap_or("");
            if b64.is_empty() {
                return None;
            }
            let digest = Sha256::digest(b64.as_bytes());
            let w = payload.width.unwrap_or(0);
            let h = payload.height.unwrap_or(0);
            Some(format!("image:{digest:x}:{w}x{h}"))
        }
    }
}

/// Fingerprint the live OS clipboard without building a payload.
/// Used by the future watcher to detect changes cheaply.
pub fn local_fingerprint() -> Option<String> {
    let payload = read_local().ok()??;
    payload_fingerprint(&payload)
}

/// Minimal standard-base64 encode (no external crate: `base64` is only a
/// desktop dependency, but `share` builds on mobile too).
fn b64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[((triple >> 18) & 63) as usize] as char);
        out.push(ALPHABET[((triple >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[((triple >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[(triple & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Minimal standard-base64 decode, rejecting non-alphabet characters.
fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    fn value(byte: u8) -> Result<u32, String> {
        match byte {
            b'A'..=b'Z' => Ok((byte - b'A') as u32),
            b'a'..=b'z' => Ok((byte - b'a' + 26) as u32),
            b'0'..=b'9' => Ok((byte - b'0' + 52) as u32),
            b'+' => Ok(62),
            b'/' => Ok(63),
            b'=' => Ok(0),
            _ => Err(format!("invalid base64 character: {byte:#x}")),
        }
    }
    let bytes = input.trim().as_bytes();
    if bytes.is_empty() {
        return Ok(Vec::new());
    }
    if !bytes.len().is_multiple_of(4) {
        return Err("invalid base64 length".to_string());
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for chunk in bytes.chunks(4) {
        let pad = chunk.iter().rev().take_while(|&&b| b == b'=').count();
        if pad > 2 {
            return Err("invalid base64 padding".to_string());
        }
        let sextets: Vec<u32> = chunk
            .iter()
            .map(|&b| value(b))
            .collect::<Result<_, _>>()?;
        let triple =
            (sextets[0] << 18) | (sextets[1] << 12) | (sextets[2] << 6) | sextets[3];
        out.push(((triple >> 16) & 0xFF) as u8);
        if pad < 2 {
            out.push(((triple >> 8) & 0xFF) as u8);
        }
        if pad < 1 {
            out.push((triple & 0xFF) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_seq_fingerprint_shapes() {
        let payload = ClipboardPayload::text("hello".to_string(), 7, "peer-a".to_string());
        let fp = payload_fingerprint(&payload);
        assert!(fp.is_some_and(|s| s.starts_with("text:")));
        let img = ClipboardPayload::image("aGVsbG8=".to_string(), 2, 3, 1, String::new());
        let fp_img = payload_fingerprint(&img);
        assert!(fp_img.is_some_and(|s| s.starts_with("image:")));
        assert!(payload_fingerprint(&ClipboardPayload {
            kind: ClipboardKind::Text,
            text: Some(String::new()),
            image_b64: None,
            width: None,
            height: None,
            seq: 0,
            origin_id: String::new(),
        })
        .is_none());
    }

    #[test]
    fn b64_roundtrip() {
        for raw in [&[][..], &[0u8], &[1, 2], &[1, 2, 3], &[255, 254, 253, 252]] {
            let encoded = b64_encode(raw);
            let decoded = b64_decode(&encoded).expect("decode");
            assert_eq!(decoded, raw);
        }
        assert_eq!(b64_encode(b"hello"), "aGVsbG8=");
        assert!(b64_decode("!!!").is_err());
    }
}
