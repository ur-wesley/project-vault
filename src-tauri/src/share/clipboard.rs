//! Clipboard sync for Vault Share: text/image payloads with sequence
//! numbers, SHA-256 content-hash loop suppression, and a 500 ms auto-sync
//! watcher + Enter-transition sync.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{codes, StableError};
use crate::share::state::ShareState;

pub const MAX_CLIPBOARD_BYTES: usize = 10 * 1024 * 1024;
pub const CLIPBOARD_POLL_MS: u64 = 500;

static CLIPBOARD_WATCHER_RUNNING: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClipboardKind {
    #[default]
    Text,
    Image,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClipboardPayload {
    pub kind: ClipboardKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default)]
    pub seq: u64,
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
        return Ok(Some(ClipboardPayload::text(text, 0, String::new())));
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
            Ok(Some(ClipboardPayload::image(
                b64_encode(&img.bytes),
                width,
                height,
                0,
                String::new(),
            )))
        }
        Err(_) => Ok(None),
    }
}

pub fn apply_remote(state: &ShareState, payload: &ClipboardPayload) -> Result<bool, StableError> {
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    let fp = payload_fingerprint(payload);
    let (enabled, stale, same_hash) = {
        let inner = state.lock()?;
        let enabled = inner.conditions.clipboard_enabled;
        let stale = payload.seq != 0 && payload.seq <= inner.last_applied_seq;
        let same_hash = fp.is_some() && inner.clipboard_last_hash == fp;
        (enabled, stale, same_hash)
    };
    if !enabled || stale || same_hash {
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
        if fp.is_some() {
            inner.clipboard_last_hash = fp;
        }
    }
    Ok(true)
}

pub fn next_seq(state: &ShareState) -> Result<u64, StableError> {
    let mut inner = state.lock()?;
    inner.clipboard_seq = inner.clipboard_seq.saturating_add(1);
    Ok(inner.clipboard_seq)
}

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

/// Spawn the automatic 500 ms clipboard watcher (idempotent). Exits when Share disables.
pub fn ensure_clipboard_watcher(state: ShareState) {
    if CLIPBOARD_WATCHER_RUNNING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_millis(CLIPBOARD_POLL_MS));
        // Seed initial hash without broadcasting stale startup clipboard.
        if let Ok(Some(p)) = tokio::task::spawn_blocking(read_local).await.unwrap_or(Ok(None)) {
            if let Ok(mut inner) = state.lock() {
                inner.clipboard_last_hash = payload_fingerprint(&p);
            }
        }
        loop {
            tick.tick().await;
            let (enabled, clip_ok, has_peers) = state
                .lock()
                .map(|i| {
                    (
                        i.enabled,
                        i.conditions.clipboard_enabled,
                        i.trusted_peers.iter().any(|p| p.clipboard_enabled),
                    )
                })
                .unwrap_or((false, false, false));
            if !enabled {
                break;
            }
            if !clip_ok || !has_peers {
                continue;
            }
            let Ok(Ok(Some(mut payload))) = tokio::task::spawn_blocking(read_local).await else {
                continue;
            };
            let Some(fp) = payload_fingerprint(&payload) else {
                continue;
            };
            let changed = state
                .lock()
                .map(|inner| inner.clipboard_last_hash.as_ref() != Some(&fp))
                .unwrap_or(false);
            if !changed {
                continue;
            }
            if let Ok(mut inner) = state.lock() {
                inner.clipboard_last_hash = Some(fp);
            }
            let Ok(seq) = next_seq(&state) else { continue };
            let own_id = crate::share::tls::ensure_identity(&state).ok();
            let own_fp = own_id
                .as_ref()
                .map(|i| i.fingerprint.clone())
                .unwrap_or_default();
            payload.seq = seq;
            payload.origin_id = own_fp.clone();
            let presence = crate::share::net::FramePresence::from_state(&state, &own_fp);
            let targets = collect_clipboard_targets(&state);
            for (ip, port, peer_fp) in targets {
                let p_clone = payload.clone();
                let pres = presence.clone();
                let id_clone = own_id.clone();
                tokio::spawn(async move {
                    let _ = crate::share::net::send_clipboard(
                        &ip,
                        port,
                        &peer_fp,
                        &p_clone,
                        &pres,
                        id_clone.as_deref(),
                    )
                    .await;
                });
            }
        }
        CLIPBOARD_WATCHER_RUNNING.store(false, Ordering::SeqCst);
    });
}

/// Push current clipboard on `Enter` transition so freshly copied content is
/// immediately available on the target peer.
pub fn sync_on_enter(state: ShareState, peer_id: String) {
    tokio::spawn(async move {
        let enabled = state
            .lock()
            .map(|i| {
                i.enabled
                    && i.conditions.clipboard_enabled
                    && i.trusted_peers
                        .iter()
                        .find(|p| p.id == peer_id || p.fingerprint == peer_id)
                        .is_some_and(|p| p.clipboard_enabled)
            })
            .unwrap_or(false);
        if !enabled {
            return;
        }
        let Ok(Ok(Some(mut payload))) = tokio::task::spawn_blocking(read_local).await else {
            return;
        };
        let Some((ip, port, peer_fp)) =
            crate::share::reverse::resolve_poll_target(&state, &peer_id)
        else {
            return;
        };
        let Ok(seq) = next_seq(&state) else { return };
        let own_id = crate::share::tls::ensure_identity(&state).ok();
        let own_fp = own_id
            .as_ref()
            .map(|i| i.fingerprint.clone())
            .unwrap_or_default();
        payload.seq = seq;
        payload.origin_id = own_fp.clone();
        if let Some(fp) = payload_fingerprint(&payload) {
            if let Ok(mut inner) = state.lock() {
                inner.clipboard_last_hash = Some(fp);
            }
        }
        let presence = crate::share::net::FramePresence::from_state(&state, &own_fp);
        let _ = crate::share::net::send_clipboard(
            &ip,
            port,
            &peer_fp,
            &payload,
            &presence,
            own_id.as_deref(),
        )
        .await;
    });
}

fn collect_clipboard_targets(state: &ShareState) -> Vec<(String, u16, String)> {
    let Ok(inner) = state.lock() else {
        return Vec::new();
    };
    inner
        .trusted_peers
        .iter()
        .filter(|p| p.clipboard_enabled && !p.fingerprint.trim().is_empty())
        .filter_map(|t| {
            let live = inner
                .peers
                .iter()
                .find(|p| p.id == t.id || p.fingerprint == t.fingerprint);
            let ip = live
                .map(|p| p.ip.clone())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| t.ip.clone());
            let port = live
                .map(|p| p.port)
                .filter(|p| *p != 0)
                .unwrap_or(t.port);
            if ip.trim().is_empty() || port == 0 {
                None
            } else {
                Some((ip, port, t.fingerprint.clone()))
            }
        })
        .collect()
}

fn b64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn b64_decode(input: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(input.trim())
        .map_err(|e| format!("bad base64: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_seq_fingerprint_shapes() {
        let payload = ClipboardPayload::text("hello".to_string(), 7, "peer-a".to_string());
        assert!(payload_fingerprint(&payload).is_some_and(|s| s.starts_with("text:")));
        let img = ClipboardPayload::image("aGVsbG8=".to_string(), 2, 3, 1, String::new());
        assert!(payload_fingerprint(&img).is_some_and(|s| s.starts_with("image:")));
    }

    #[test]
    fn b64_roundtrip() {
        for raw in [&[][..], &[0u8], &[1, 2], &[1, 2, 3], &[255, 254, 253, 252]] {
            assert_eq!(b64_decode(&b64_encode(raw)).expect("decode"), raw);
        }
        assert!(b64_decode("!!!").is_err());
    }
}
