//! Inbound mTLS connection handlers, cryptographic SPKI peer authentication,
//! and peer presence bookkeeping.

use std::net::SocketAddr;
use std::time::Duration;

use serde_json::json;
use tokio::net::TcpStream;
use tokio_rustls::TlsAcceptor;

use super::{
    now_ms, read_frame, shutdown_stream, write_frame, FramePresence, CALV_INTERVAL_SECS,
    PEER_STALE_MS, PEER_TIMEOUT_SECS,
};
use crate::share::state::{ShareMode, ShareState};
use crate::share::tls;

/// Extract the verified SPKI fingerprint from the client certificate presented
/// during the mTLS handshake. Returns `None` when the client presented no cert.
pub fn peer_cert_fingerprint(
    tls: &tokio_rustls::server::TlsStream<TcpStream>,
) -> Option<String> {
    let (_, server_conn) = tls.get_ref();
    let certs = server_conn.peer_certificates()?;
    let leaf = certs.first()?;
    tls::spki_fingerprint_of_cert(leaf.as_ref()).ok()
}

pub(crate) async fn handle_peer(
    state: ShareState,
    acceptor: TlsAcceptor,
    stream: TcpStream,
    addr: SocketAddr,
) {
    let mut tls = match acceptor.accept(stream).await {
        Ok(tls) => tls,
        Err(e) => {
            eprintln!("[share] tls accept from {} failed: {}", addr, e);
            return;
        }
    };
    let authed_fp = peer_cert_fingerprint(&tls);
    let first = match tokio::time::timeout(
        Duration::from_secs(PEER_TIMEOUT_SECS),
        read_frame(&mut tls),
    )
    .await
    {
        Ok(Ok(frame)) => frame,
        _ => return,
    };
    let kind = first
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    if kind == "pair-ca" {
        if let Err(e) = crate::share::pairing::run_responder(
            &state,
            &mut tls,
            addr,
            &first,
            authed_fp.as_deref(),
        )
        .await
        {
            eprintln!("[share] pairing responder: {}", e);
        }
        return;
    }
    if kind == "pair-pick" {
        if let Err(e) = crate::share::pairing::run_pick_responder(&state, &mut tls, &first).await {
            eprintln!("[share] pairing pick: {}", e);
        }
        return;
    }
    if kind == "channel-hello" {
        let Some(ref fp) = authed_fp else {
            eprintln!("[share] drop channel-hello from {} without mTLS client cert", addr.ip());
            return;
        };
        if !state.is_trusted(fp) {
            eprintln!("[share] drop channel-hello from untrusted mTLS peer {}", addr.ip());
            return;
        }
        note_peer(&state, addr, &first, Some(fp));
        crate::share::reverse::serve_channel(state, &mut tls, addr, fp.clone()).await;
        return;
    }
    if kind == "audio-stream" {
        let Some(ref fp) = authed_fp else {
            eprintln!("[share] drop audio-stream from {} without mTLS client cert", addr.ip());
            return;
        };
        if !state.is_trusted(fp) {
            eprintln!("[share] drop audio-stream from untrusted mTLS peer {}", addr.ip());
            return;
        }
        note_peer(&state, addr, &first, Some(fp));
        crate::share::audio::serve_audio_stream(state, &mut tls, addr, fp.clone()).await;
        return;
    }
    if kind == "poll" {
        let Some(ref fp) = authed_fp else {
            eprintln!("[share] drop poll from {} without mTLS client cert", addr.ip());
            return;
        };
        note_peer(&state, addr, &first, Some(fp));
        crate::share::reverse::note_client_poll(&state, fp, now_ms());
        let batch = if let Some(peer_id) = crate::share::reverse::resolve_poll_peer(&state, fp) {
            crate::share::reverse::drain(&state, &peer_id)
        } else {
            Vec::new()
        };
        let presence = FramePresence::best_effort(&state);
        let _ = write_frame(
            &mut tls,
            &json!({
                "kind": "batch",
                "events": batch,
                "fingerprint": presence.fingerprint,
                "mode": presence.mode,
                "device": presence.device,
            }),
        )
        .await;
        shutdown_stream(&mut tls).await;
        return;
    }
    if apply_inbound_frame(&state, &first, addr, authed_fp.as_deref()) {
        note_peer(&state, addr, &first, authed_fp.as_deref());
    }
    let mut calv = tokio::time::interval(Duration::from_secs(CALV_INTERVAL_SECS));
    calv.tick().await;
    loop {
        tokio::select! {
            _ = calv.tick() => {
                let presence = FramePresence::best_effort(&state);
                if write_frame(&mut tls, &json!({
                    "kind": "calv",
                    "ts": now_ms(),
                    "port": presence.port,
                    "fingerprint": presence.fingerprint,
                    "mode": presence.mode,
                    "device": presence.device,
                })).await.is_err() {
                    break;
                }
            }
            next = tokio::time::timeout(Duration::from_secs(PEER_TIMEOUT_SECS), read_frame(&mut tls)) => {
                match next {
                    Ok(Ok(frame)) => {
                        if apply_inbound_frame(&state, &frame, addr, authed_fp.as_deref()) {
                            note_peer(&state, addr, &frame, authed_fp.as_deref());
                        }
                    }
                    _ => break,
                }
            }
        }
    }
}

/// Apply one non-pairing inbound frame. All trusted actions (`input`,
/// `clipboard`, `audio`) require an mTLS-verified `authed_fp` that is pinned
/// in `trusted_peers` — JSON `"fingerprint"` alone is NEVER accepted.
pub(crate) fn apply_inbound_frame(
    state: &ShareState,
    frame: &serde_json::Value,
    addr: SocketAddr,
    authed_fp: Option<&str>,
) -> bool {
    let kind = frame.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    let trusted_fp = authed_fp.filter(|fp| state.is_trusted(fp));
    if kind == "input" {
        let Some(fp) = trusted_fp else {
            eprintln!("[share] drop input from unauthenticated/untrusted peer {}", addr.ip());
            return false;
        };
        if let Some(raw) = frame.get("event") {
            match serde_json::from_value::<crate::share::input::InputEvent>(raw.clone()) {
                Ok(ev) => {
                    let _ = crate::share::input::apply_remote_event(state, ev, fp);
                }
                Err(e) => eprintln!("[share] bad input event: {}", e),
            }
        }
        return true;
    }
    if kind == "clipboard" {
        let Some(_fp) = trusted_fp else {
            eprintln!("[share] drop clipboard from unauthenticated/untrusted peer {}", addr.ip());
            return false;
        };
        let payload = frame.get("payload").cloned().unwrap_or(frame.clone());
        match serde_json::from_value::<crate::share::clipboard::ClipboardPayload>(payload) {
            Ok(payload) => match crate::share::clipboard::apply_remote(state, &payload) {
                Ok(true) => eprintln!(
                    "[share] clipboard applied seq={} kind={:?}",
                    payload.seq, payload.kind
                ),
                Ok(false) => {}
                Err(e) => eprintln!("[share] clipboard apply failed: {}", e),
            },
            Err(e) => eprintln!("[share] bad clipboard payload: {}", e),
        }
        return true;
    }
    if kind == "audio" {
        return crate::share::audio::apply_audio_frame(state, frame, addr, authed_fp);
    }
    true
}

pub(crate) fn note_peer(
    state: &ShareState,
    addr: SocketAddr,
    frame: &serde_json::Value,
    authed_fp: Option<&str>,
) {
    let Ok(mut inner) = state.lock() else { return };
    let ip = addr.ip().to_string();
    let now = now_ms();
    let field = |key: &str| {
        frame
            .get(key)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string()
    };
    let fingerprint = authed_fp
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let fp = field("fingerprint");
            if fp.is_empty() {
                field("fp")
            } else {
                fp
            }
        });
    let trusted = !fingerprint.is_empty()
        && inner
            .trusted_peers
            .iter()
            .any(|p| p.fingerprint == fingerprint || p.id == fingerprint);
    let id = if fingerprint.is_empty() {
        ip.clone()
    } else {
        fingerprint.clone()
    };
    let hostname = {
        let claimed = field("device");
        if claimed.is_empty() {
            ip.clone()
        } else {
            claimed
        }
    };
    let role = {
        let claimed = field("role");
        if !trusted {
            "untrusted".to_string()
        } else if claimed.is_empty() {
            "peer".to_string()
        } else {
            claimed
        }
    };
    let claimed_mode = {
        let raw = field("mode");
        let raw = if raw.is_empty() { field("peer_mode") } else { raw };
        let raw = if raw.is_empty() { field("peerMode") } else { raw };
        ShareMode::normalize_peer_mode(&raw)
    };
    let claimed_port = frame.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    if let Some(peer) = inner.peers.iter_mut().find(|p| {
        p.id == id || (!fingerprint.is_empty() && p.fingerprint == fingerprint)
    }) {
        peer.last_seen = now;
        if peer.addresses.is_empty() {
            peer.addresses = vec![peer.ip.clone()];
        }
        if !peer.addresses.contains(&ip) {
            peer.addresses.push(ip.clone());
            peer.addresses
                .sort_by_key(|c| (crate::share::discovery::rank_ip_str(c), c.clone()));
        }
        let stored_rank = crate::share::discovery::rank_ip_str(&peer.ip);
        let live_rank = crate::share::discovery::rank_ip_str(&ip);
        if stored_rank >= 3 && live_rank < stored_rank {
            peer.ip = ip;
        }
        if peer.hostname == peer.ip {
            peer.hostname = hostname;
        }
        if !fingerprint.is_empty() {
            peer.fingerprint = fingerprint.clone();
        }
        if claimed_port != 0 {
            peer.port = claimed_port;
        }
        if !claimed_mode.is_empty() {
            peer.peer_mode = claimed_mode.clone();
        }
        peer.role = role;
    } else {
        inner.peers.push(crate::share::state::PeerInfo {
            id,
            hostname,
            ip: ip.clone(),
            fingerprint: fingerprint.clone(),
            role,
            peer_mode: claimed_mode.clone(),
            last_seen: now,
            discovered_at: now,
            port: if claimed_port != 0 {
                claimed_port
            } else {
                addr.port()
            },
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            addresses: vec![ip],
        });
    }
    if !claimed_mode.is_empty() && !fingerprint.is_empty() {
        if let Some(trusted_peer) = inner
            .trusted_peers
            .iter_mut()
            .find(|p| p.fingerprint == fingerprint || p.id == fingerprint)
        {
            trusted_peer.peer_mode = claimed_mode;
        }
    }
    retain_active_and_trusted(&mut inner, now);
}

pub(crate) fn note_manual_peer(
    state: &ShareState,
    ip: &str,
    port: u16,
    fingerprint: &str,
) -> crate::share::state::PeerInfo {
    let now = now_ms();
    let id = if fingerprint.is_empty() {
        format!("{ip}:{port}")
    } else {
        fingerprint.to_string()
    };
    if let Ok(mut inner) = state.lock() {
        if let Some(peer) = inner.peers.iter_mut().find(|p| {
            p.id == id || (!fingerprint.is_empty() && p.fingerprint == fingerprint)
        }) {
            peer.last_seen = now;
            peer.ip = ip.to_string();
            peer.port = port;
            peer.role = "manual".to_string();
            if peer.addresses.is_empty() {
                peer.addresses = vec![ip.to_string()];
            } else if !peer.addresses.iter().any(|c| c == ip) {
                peer.addresses.push(ip.to_string());
                peer.addresses
                    .sort_by_key(|c| (crate::share::discovery::rank_ip_str(c), c.clone()));
            }
            if !fingerprint.is_empty() {
                peer.fingerprint = fingerprint.to_string();
            }
        } else {
            inner.peers.push(crate::share::state::PeerInfo {
                id: id.clone(),
                hostname: ip.to_string(),
                ip: ip.to_string(),
                fingerprint: fingerprint.to_string(),
                role: "manual".to_string(),
                peer_mode: String::new(),
                last_seen: now,
                discovered_at: now,
                port,
                mouse_enabled: true,
                keyboard_enabled: true,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: None,
                addresses: vec![ip.to_string()],
            });
        }
        retain_active_and_trusted(&mut inner, now);
        if let Some(peer) = inner.peers.iter().find(|p| p.id == id) {
            return peer.clone();
        }
    }
    crate::share::state::PeerInfo {
        id,
        hostname: ip.to_string(),
        ip: ip.to_string(),
        fingerprint: fingerprint.to_string(),
        role: "manual".to_string(),
        peer_mode: String::new(),
        last_seen: now,
        discovered_at: now,
        port,
        mouse_enabled: true,
        keyboard_enabled: true,
        clipboard_enabled: true,
        audio_enabled: true,
        layout_position: None,
        addresses: vec![ip.to_string()],
    }
}

fn retain_active_and_trusted(inner: &mut crate::share::state::ShareInner, now: i64) {
    let active = inner.active_peer.clone();
    let controlled = inner.controlled_by.clone();
    let pinned: Vec<(String, String)> = inner
        .trusted_peers
        .iter()
        .map(|t| (t.id.clone(), t.fingerprint.clone()))
        .collect();
    inner.peers.retain(|p| {
        if now.saturating_sub(p.last_seen) < PEER_STALE_MS {
            return true;
        }
        if let Some(a) = active.as_deref() {
            if p.id == a || (!p.fingerprint.is_empty() && p.fingerprint == a) {
                return true;
            }
        }
        if let Some(c) = controlled.as_deref() {
            if p.id == c || (!p.fingerprint.is_empty() && p.fingerprint == c) {
                return true;
            }
        }
        pinned.iter().any(|(id, fp)| {
            p.id == *id || (!p.fingerprint.is_empty() && (&p.fingerprint == fp || &p.fingerprint == id))
        })
    });
}
