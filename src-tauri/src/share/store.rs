//! Persistent storage for Vault Share: TLS identity (`share-identity.json`)
//! and share configuration/trusted peers (`share-state.json`) inside `app_data_dir`.
//! Uses atomic temp-file + rename writes so crashes never corrupt state.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{codes, StableError};
use crate::share::audio::AudioConfig;
use crate::share::input::{PeerEdge, ShareConditions};
use crate::share::state::{ShareMode, ShareState, TrustedPeer, DEFAULT_SHARE_PORT};
use crate::share::tls::ServerIdentity;

const IDENTITY_FILE: &str = "share-identity.json";
const STATE_FILE: &str = "share-state.json";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PersistedIdentity {
    cert_b64: String,
    key_b64: String,
    fingerprint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PersistedShareState {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub mode: ShareMode,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub device_name: String,
    #[serde(default)]
    pub trusted_peers: Vec<TrustedPeer>,
    #[serde(default)]
    pub layout: HashMap<String, PeerEdge>,
    #[serde(default)]
    pub conditions: ShareConditions,
    #[serde(default)]
    pub audio_config: AudioConfig,
}

fn default_port() -> u16 {
    DEFAULT_SHARE_PORT
}

impl Default for PersistedShareState {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: ShareMode::Off,
            port: DEFAULT_SHARE_PORT,
            device_name: String::new(),
            trusted_peers: Vec::new(),
            layout: HashMap::new(),
            conditions: ShareConditions::default(),
            audio_config: AudioConfig::default(),
        }
    }
}

fn fail(what: impl Into<String>) -> StableError {
    StableError::new(codes::INTERNAL, what.into())
}

fn b64_encode(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn b64_decode(s: &str) -> Result<Vec<u8>, StableError> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(s.trim())
        .map_err(|e| fail(format!("share store decode: {e}")))
}

/// Write `bytes` atomically via sibling temp file + rename.
fn write_atomic(path: &Path, bytes: &[u8], secret: bool) -> Result<(), StableError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| fail(format!("share store mkdir {}: {e}", parent.display())))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)
        .map_err(|e| fail(format!("share store write {}: {e}", tmp.display())))?;
    #[cfg(unix)]
    if secret {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = secret;
    // On Windows std::fs::rename replaces existing files atomically on NTFS.
    std::fs::rename(&tmp, path)
        .map_err(|e| fail(format!("share store rename {}: {e}", path.display())))?;
    Ok(())
}

/// Load persisted TLS identity from `dir/share-identity.json` if present and valid.
pub fn load_identity(dir: &Path) -> Option<ServerIdentity> {
    let path = dir.join(IDENTITY_FILE);
    let raw = std::fs::read(&path).ok()?;
    let parsed: PersistedIdentity = serde_json::from_slice(&raw).ok()?;
    let cert_der = b64_decode(&parsed.cert_b64).ok()?;
    let key_der = b64_decode(&parsed.key_b64).ok()?;
    if cert_der.is_empty() || key_der.is_empty() || parsed.fingerprint.trim().is_empty() {
        return None;
    }
    let actual_fp = crate::share::tls::spki_fingerprint_of_cert(&cert_der).ok()?;
    if actual_fp != parsed.fingerprint {
        return None;
    }
    Some(ServerIdentity {
        cert_der,
        key_der,
        fingerprint: parsed.fingerprint,
    })
}

/// Save TLS identity to `dir/share-identity.json`.
pub fn save_identity(dir: &Path, id: &ServerIdentity) -> Result<(), StableError> {
    let payload = PersistedIdentity {
        cert_b64: b64_encode(&id.cert_der),
        key_b64: b64_encode(&id.key_der),
        fingerprint: id.fingerprint.clone(),
    };
    let bytes =
        serde_json::to_vec_pretty(&payload).map_err(|e| fail(format!("share id encode: {e}")))?;
    write_atomic(&dir.join(IDENTITY_FILE), &bytes, true)
}

/// Load persisted share state from `dir/share-state.json`.
pub fn load_state_file(dir: &Path) -> Option<PersistedShareState> {
    let path = dir.join(STATE_FILE);
    let raw = std::fs::read(&path).ok()?;
    serde_json::from_slice::<PersistedShareState>(&raw).ok()
}

/// Save share state snapshot to `dir/share-state.json`.
pub fn save_state_file(dir: &Path, snap: &PersistedShareState) -> Result<(), StableError> {
    let bytes =
        serde_json::to_vec_pretty(snap).map_err(|e| fail(format!("share state encode: {e}")))?;
    write_atomic(&dir.join(STATE_FILE), &bytes, false)
}

/// Configure `data_dir` on `ShareState` and load persisted state + identity if present.
pub fn init_state_from_dir(state: &ShareState, dir: PathBuf) {
    if let Ok(mut inner) = state.lock() {
        inner.data_dir = Some(dir.clone());
        if let Some(id) = load_identity(&dir) {
            inner.fingerprint = id.fingerprint.clone();
            inner.identity = Some(std::sync::Arc::new(id));
        }
        if let Some(saved) = load_state_file(&dir) {
            inner.enabled = saved.enabled;
            inner.mode = saved.mode;
            inner.port = if saved.port == 0 {
                DEFAULT_SHARE_PORT
            } else {
                saved.port
            };
            if !saved.device_name.trim().is_empty() {
                inner.device_name = saved.device_name;
            }
            inner.trusted_peers = saved.trusted_peers;
            inner.layout = saved.layout;
            inner.conditions = saved.conditions;
            inner.audio_config = saved.audio_config.clone();
            let cfg = &inner.audio_config;
            crate::share::audio::set_playback_level(cfg.output_volume, cfg.muted);
            crate::share::audio::set_input_gain(cfg.input_gain);
            crate::share::audio::sync_ptt_hotkey(&cfg.ptt_hotkey);
            let lock_vk = crate::share::capture::parse_lock_vk(&inner.conditions.lock_hotkey);
            crate::share::capture::set_lock_vk(lock_vk);
        }
    }
}

/// Persist the current `ShareState` snapshot if `data_dir` is configured.
/// Best-effort: logs errors without failing caller operations.
pub fn persist_state(state: &ShareState) {
    let (dir, snap) = {
        let Ok(inner) = state.lock() else { return };
        let Some(dir) = inner.data_dir.clone() else {
            return;
        };
        let snap = PersistedShareState {
            enabled: inner.enabled,
            mode: inner.mode,
            port: inner.port,
            device_name: inner.device_name.clone(),
            trusted_peers: inner.trusted_peers.clone(),
            layout: inner.layout.clone(),
            conditions: inner.conditions.clone(),
            audio_config: inner.audio_config.clone(),
        };
        (dir, snap)
    };
    if let Err(e) = save_state_file(&dir, &snap) {
        eprintln!("[share] persist state failed: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share::tls;

    #[test]
    fn identity_and_state_roundtrip_across_restart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let s1 = ShareState::default();
        init_state_from_dir(&s1, dir.path().to_path_buf());
        let id1 = tls::ensure_identity(&s1).expect("ensure id1");
        {
            let mut inner = s1.lock().expect("lock");
            inner.enabled = true;
            inner.mode = ShareMode::Server;
            inner.port = 24805;
            inner.device_name = "workstation-1".to_string();
            inner.trusted_peers.push(TrustedPeer {
                id: "fp-client".to_string(),
                fingerprint: "fp-client".to_string(),
                hostname: "macbook".to_string(),
                ip: "192.168.1.50".to_string(),
                first_seen: 123,
                port: 24800,
                mouse_enabled: true,
                keyboard_enabled: true,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: Some("right".to_string()),
                role_at_pair: "controller".to_string(),
                peer_mode: "client".to_string(),
                addresses: vec!["192.168.1.50".to_string()],
            });
            inner.layout.insert("fp-client".to_string(), PeerEdge::Right);
        }
        persist_state(&s1);

        // Simulate fresh process restart with same data_dir.
        let s2 = ShareState::default();
        init_state_from_dir(&s2, dir.path().to_path_buf());
        let id2 = tls::ensure_identity(&s2).expect("ensure id2");
        assert_eq!(id1.fingerprint, id2.fingerprint, "identity fingerprint persists");
        let inner = s2.lock().expect("lock2");
        assert!(inner.enabled);
        assert_eq!(inner.mode, ShareMode::Server);
        assert_eq!(inner.port, 24805);
        assert_eq!(inner.device_name, "workstation-1");
        assert_eq!(inner.trusted_peers.len(), 1);
        assert_eq!(inner.trusted_peers[0].hostname, "macbook");
        assert_eq!(inner.layout.get("fp-client"), Some(&PeerEdge::Right));
    }
}
