//! TLS TCP transport for Vault Share: server accept loop, TLS client,
//! length-prefixed JSON frames (4-byte BE length, 4 MiB cap) and a CALV
//! keep-alive (every 3 s, peer timeout after 9 s). Binds 0.0.0.0 so LAN
//! peers can connect; no mDNS yet.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ServerConfig};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::error::{codes, StableError};
use crate::share::state::{ShareMode, ShareState, DEFAULT_SHARE_PORT};
use crate::share::tls::{self, PinVerifier, ServerIdentity};

// Re-export frame helpers at their historic `net::` paths so pairing,
// audio and command call sites keep working unchanged.
pub use crate::share::frames::{MAX_FRAME_BYTES, frame_field, is_peer_closed_msg, read_frame, read_frame_timeout, shutdown_stream, write_frame};

pub const CALV_INTERVAL_SECS: u64 = 3;
pub const PEER_TIMEOUT_SECS: u64 = 9;
pub const CONNECT_TIMEOUT_SECS: u64 = 5;
/// Bound on the TLS handshake itself. `connect_tls` used to bound only the
/// TCP connect: a peer that accepts TCP then stalls the handshake held every
/// Enter/Leave dial forever — while the server already holds AWAY (both
/// machines frozen, no watchdog fires because no motion was ever attempted).
pub const HANDSHAKE_TIMEOUT_SECS: u64 = 5;
/// Rare dials (once per session) stay awaited but bounded: an offline peer
/// must not freeze the forward tick or a Tauri command on the 5 s connect
/// timeout, let alone on an unbounded handshake.
pub const ENTER_DIAL_TIMEOUT_MS: u64 = 1_200;
pub const LEAVE_DIAL_TIMEOUT_MS: u64 = 800;
pub const PEER_STALE_MS: i64 = 30_000;

/// Live sender presence stamped on outbound frames (hello, calv, input,
/// clipboard) so the receiver can track the peer's share mode without
/// another round trip. `mode` is normalized to `server`/`client`/`""`
/// (unknown); `role` is deliberately absent — the receiver classifies
/// `role` itself (`lan`/`manual`/`untrusted`/`peer`).
#[derive(Clone, Debug, Default)]
pub struct FramePresence {
    pub fingerprint: String,
    pub mode: String,
    pub device: String,
    pub port: u16,
}

impl FramePresence {
    /// Snapshot our live presence. `own_fp` is the TLS SPKI fingerprint
    /// (fetch via `tls::ensure_identity` at the call site so identity
    /// failures keep their existing `?` behavior).
    pub fn from_state(state: &ShareState, own_fp: &str) -> Self {
        let (mode, device, port) = state
            .lock()
            .map(|inner| {
                (
                    ShareMode::normalize_peer_mode(inner.mode.as_str()),
                    inner.device_name.clone(),
                    inner.port,
                )
            })
            .unwrap_or_default();
        Self {
            fingerprint: own_fp.to_string(),
            mode,
            device,
            port,
        }
    }

    /// Best-effort variant for loops that must not fail (calv tick):
    /// falls back to the stored state fingerprint when identity fails.
    pub fn best_effort(state: &ShareState) -> Self {
        let fp = tls::ensure_identity(state)
            .map(|identity| identity.fingerprint.clone())
            .unwrap_or_else(|_| {
                state
                    .lock()
                    .map(|inner| inner.fingerprint.clone())
                    .unwrap_or_default()
            });
        Self::from_state(state, &fp)
    }
}

/// Start (or rebind) the TLS server. `port == 0` means OS-assigned random:
/// the actual port is stored in state before returning, so callers never
/// race the accept loop. A non-zero port is tried first, then random, then
/// [`DEFAULT_SHARE_PORT`].
pub async fn start_server(state: ShareState, port: u16) -> Result<(), StableError> {
    {
        let inner = state.lock()?;
        let serving = inner.server_running.load(Ordering::SeqCst);
        let stopping = inner.server_stop.load(Ordering::SeqCst);
        // Already serving: keep the current (possibly random) port unless a
        // *different* explicit port was requested.
        if serving && !stopping && (port == 0 || inner.port == port) {
            return Ok(());
        }
        inner.server_stop.store(true, Ordering::SeqCst);
    }
    let identity = tls::ensure_identity(&state)?;
    let config = server_config(&identity)?;
    let (listener, actual) = bind_share_listener(port).await.map_err(|e| {
        StableError::new(
            codes::INTERNAL,
            format!(
                "share server bind failed (tried {} then random/{}): {}. Allow Project Vault through Windows Firewall (private networks) instead of opening a fixed port.",
                port, DEFAULT_SHARE_PORT, e
            ),
        )
    })?;
    let stop = Arc::new(AtomicBool::new(false));
    {
        let mut inner = state.lock()?;
        inner.port = actual;
        inner.server_stop = stop.clone();
        inner.server_running.store(false, Ordering::SeqCst);
    }
    tokio::spawn(run_server(state.clone(), listener, config, stop));
    // Wait (bounded) until the accept loop marks itself running so inbound
    // peers (pairing responder answers, input targets) can dial us
    // immediately after this returns.
    for _ in 0..20 {
        let running = state
            .lock()
            .map(|inner| inner.server_running.load(Ordering::SeqCst))
            .unwrap_or(false);
        if running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Signal the server loop to stop. Idempotent.
pub fn stop_server(state: &ShareState) -> Result<(), StableError> {
    let inner = state.lock()?;
    inner.server_stop.store(true, Ordering::SeqCst);
    inner.server_running.store(false, Ordering::SeqCst);
    Ok(())
}

/// TLS client: connect to `ip:port`, pin-check the server cert, send hello.
/// The hello carries our live presence (mode + device + fingerprint + our
/// listening port) so the peer tracks us without waiting for mDNS/calv.
pub async fn connect_tls(
    ip: &str,
    port: u16,
    expected_fingerprint: &str,
    presence: &FramePresence,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, StableError> {
    let mut tls = connect_tls_stream(ip, port, expected_fingerprint).await?;
    // TODO(version-unify, follow-up): unify the frame `v` with the app
    // version (older peers omit `mode`; see `normalize_peer_mode`). Kept as
    // `1` here — small fix only, no redesign.
    write_frame(&mut tls, &json!({
        "kind": "hello",
        "v": 1,
        "fingerprint": presence.fingerprint,
        "mode": presence.mode,
        "device": presence.device,
        "port": presence.port,
    })).await?;
    Ok(tls)
}

/// Persistent channel open: the same pinned TLS handshake as
/// [`connect_tls`], but the first frame is `channel-hello` so the server
/// holds ONE session multiplexing poll/batch/heartbeat (1 s idle beat, seq
/// per frame, resend-until-applied-ack) instead of ~30 handshakes/sec.
/// Callers must speak only `channel-*` kinds on the returned stream; an
/// older server never answers them (caller falls back to legacy polls).
pub async fn open_channel(
    ip: &str,
    port: u16,
    expected_fingerprint: &str,
    presence: &FramePresence,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, StableError> {
    let mut tls = connect_tls_stream(ip, port, expected_fingerprint).await?;
    write_frame(&mut tls, &json!({
        "kind": "channel-hello",
        "v": 1,
        "fingerprint": presence.fingerprint,
        "mode": presence.mode,
        "device": presence.device,
        "port": presence.port,
    })).await?;
    Ok(tls)
}

/// TCP + pinned TLS handshake with `ip:port` (no first frame): shared by
/// [`connect_tls`] (hello) and [`open_channel`] (channel-hello).
async fn connect_tls_stream(
    ip: &str,
    port: u16,
    expected_fingerprint: &str,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, StableError> {
    use std::net::IpAddr;
    use std::str::FromStr;
    let fail = |what: &str| StableError::new(codes::INTERNAL, what.to_string());
    let addr_ip =
        IpAddr::from_str(ip.trim()).map_err(|_| fail("share connect: invalid ip address"))?;
    let verifier = Arc::new(PinVerifier::new(expected_fingerprint)?);
    let config = ClientConfig::builder_with_provider(tls::crypto_provider())
        .with_protocol_versions(rustls::DEFAULT_VERSIONS)
        .map_err(|e| fail(&format!("share tls versions: {}", e)))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(config));
    let connect = TcpStream::connect((addr_ip, port));
    let stream = tokio::time::timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS), connect)
        .await
        .map_err(|_| fail(&format!("share connect: connect to {}:{} timed out after {}s (is Vault Share enabled on the other device? check same Wi-Fi/LAN and Windows Firewall)", ip.trim(), port, CONNECT_TIMEOUT_SECS)))?
        .map_err(|e| fail(&format!("share connect to {}:{} failed: {}", ip.trim(), port, e)))?;
    let tls = tokio::time::timeout(
        Duration::from_secs(HANDSHAKE_TIMEOUT_SECS),
        connector.connect(ServerName::IpAddress(addr_ip.into()), stream),
    )
    .await
    .map_err(|_| {
        fail(&format!(
            "share tls handshake with {}:{} timed out after {}s (the peer accepted TCP but stalled TLS: is Vault Share enabled on the other device with the same app version? check same Wi-Fi/LAN and allow Project Vault through Windows Firewall (private networks))",
            ip.trim(),
            port,
            HANDSHAKE_TIMEOUT_SECS
        ))
    })?
    .map_err(|e| {
        fail(&format!(
            "share tls handshake with {}:{} failed: {} (the peer rejected our hello before presenting a certificate: is Vault Share enabled on the other device with the same app version? check same Wi-Fi/LAN and allow Project Vault through Windows Firewall (private networks) — the port is picked automatically and changes on restart, so allow the app, not a fixed port; the peer logs '[share] tls accept' with its reason)",
            ip.trim(),
            port,
            e
        ))
    })?;
    Ok(tls)
}

/// TOFU connect for pairing: TLS-handshake with `ip:port` without pinning,
/// verify the handshake signature, and return the live stream plus the
/// server SPKI fingerprint. The caller pins the fingerprint only after the
/// SAS check passes.
pub async fn connect_tofu(
    ip: &str,
    port: u16,
) -> Result<(tokio_rustls::client::TlsStream<TcpStream>, String), StableError> {
    use std::net::IpAddr;
    use std::str::FromStr;
    let fail = |what: &str| StableError::new(codes::INTERNAL, what.to_string());
    let addr_ip =
        IpAddr::from_str(ip.trim()).map_err(|_| fail("share pairing: invalid ip address"))?;
    if port == 0 {
        return Err(fail("share pairing: port must be 1-65535"));
    }
    let capture = Arc::new(CaptureVerifier {
        fingerprint: Mutex::new(None),
    });
    let config = ClientConfig::builder_with_provider(tls::crypto_provider())
        .with_protocol_versions(rustls::DEFAULT_VERSIONS)
        .map_err(|e| fail(&format!("share tls versions: {}", e)))?
        .dangerous()
        .with_custom_certificate_verifier(capture.clone())
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(config));
    let stream = tokio::time::timeout(
        Duration::from_secs(CONNECT_TIMEOUT_SECS),
        TcpStream::connect((addr_ip, port)),
    )
    .await
    .map_err(|_| {
        fail(&format!(
            "share pairing: connect to {}:{} timed out after {}s (is Vault Share enabled on the other device? check same Wi-Fi/LAN and Windows Firewall)",
            ip.trim(),
            port,
            CONNECT_TIMEOUT_SECS
        ))
    })?
    .map_err(|e| {
        use std::io::ErrorKind;
        match e.kind() {
            ErrorKind::ConnectionRefused => fail(&format!(
                "share pairing: connection refused by {}:{} (is Vault Share enabled on the other device? allow Project Vault through Windows Firewall — the port is automatic, so allow the app, not a fixed port)",
                ip.trim(),
                port
            )),
            _ => fail(&format!(
                "share pairing: connect to {}:{} failed: {}",
                ip.trim(),
                port,
                e
            )),
        }
    })?;
    let tls = tokio::time::timeout(
        Duration::from_secs(CONNECT_TIMEOUT_SECS),
        connector.connect(ServerName::IpAddress(addr_ip.into()), stream),
    )
    .await
    .map_err(|_| {
        fail(&format!(
            "share pairing: TLS handshake with {}:{} timed out after {}s (network too slow or the peer stalled)",
            ip.trim(),
            port,
            CONNECT_TIMEOUT_SECS
        ))
    })?
    .map_err(|e| {
        fail(&format!(
            "share pairing tls handshake with {}:{} failed: {} (no peer certificate was received; is Vault Share enabled on the other device with the same app version? check same Wi-Fi/LAN and allow Project Vault through Windows Firewall — the port is automatic, so allow the app; the peer logs '[share] tls accept' with its reason)",
            ip.trim(),
            port,
            e
        ))
    })?;
    let fp = capture
        .fingerprint
        .lock()
        .map_err(|_| fail("share pairing lock poisoned"))?
        .clone()
        .ok_or_else(|| fail("share pairing: no server certificate"))?;
    Ok((tls, fp))
}

fn server_config(identity: &ServerIdentity) -> Result<Arc<ServerConfig>, StableError> {
    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()));
    ServerConfig::builder_with_provider(tls::crypto_provider())
        .with_protocol_versions(rustls::DEFAULT_VERSIONS)
        .map_err(|e| StableError::new(codes::INTERNAL, format!("share tls versions: {}", e)))?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map(Arc::new)
        .map_err(|e| StableError::new(codes::INTERNAL, format!("share tls config: {}", e)))
}

async fn run_server(
    state: ShareState,
    listener: TcpListener,
    config: Arc<ServerConfig>,
    stop: Arc<AtomicBool>,
) {
    if let Ok(inner) = state.lock() {
        inner.server_running.store(true, Ordering::SeqCst);
    }
    let acceptor = TlsAcceptor::from(config);
    loop {
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, addr)) => {
                        let task_state = state.clone();
                        let task_acceptor = acceptor.clone();
                        tokio::spawn(async move {
                            handle_peer(task_state, task_acceptor, stream, addr).await;
                        });
                    }
                    Err(e) => eprintln!("[share] accept failed: {}", e),
                }
            }
            _ = wait_for_stop(&stop) => break,
        }
    }
    if let Ok(inner) = state.lock() {
        inner.server_running.store(false, Ordering::SeqCst);
    }
}

async fn wait_for_stop(stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// Bind the share listener (`0` = random). Falls back to random, then
/// [`DEFAULT_SHARE_PORT`]. Returns the listener plus the actual port.
async fn bind_share_listener(requested: u16) -> std::io::Result<(TcpListener, u16)> {
    let mut candidates: Vec<u16> = Vec::with_capacity(3);
    if requested != 0 {
        candidates.push(requested);
    }
    candidates.push(0);
    if requested != DEFAULT_SHARE_PORT {
        candidates.push(DEFAULT_SHARE_PORT);
    }
    let mut last_err: Option<std::io::Error> = None;
    for port in candidates {
        let addr = format!("0.0.0.0:{}", port);
        let mut attempt = 0u32;
        loop {
            match TcpListener::bind(&addr).await {
                Ok(listener) => {
                    let actual = listener
                        .local_addr()
                        .map(|a| a.port())
                        .unwrap_or(port);
                    return Ok((listener, actual));
                }
                Err(e) => {
                    attempt += 1;
                    if attempt > 15 {
                        last_err = Some(e);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "share bind failed")
    }))
}

async fn handle_peer(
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
    // The first frame decides the flow: pairing handshakes and tap
    // exchanges are handled inline, everything else joins presence.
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
        if let Err(e) = crate::share::pairing::run_responder(&state, &mut tls, addr, &first).await
        {
            eprintln!("[share] pairing responder: {}", e);
        }
        return;
    }
    if kind == "pair-pick" {
        if let Err(e) = crate::share::pairing::run_pick_responder(&state, &mut tls, &first).await
        {
            eprintln!("[share] pairing pick: {}", e);
        }
        return;
    }
    // Persistent client-to-server channel: one TLS session multiplexing
    // poll/batch/heartbeat (see `reverse::serve_channel`). The legacy
    // one-shot `poll` branch below stays for older clients.
    if kind == "channel-hello" {
        note_peer(&state, addr, &first);
        crate::share::reverse::serve_channel(state, &mut tls, addr, claimed_fingerprint(&first)).await;
        return;
    }
    // Client-dialed steady-state pull: a controlled client dials `poll` and
    // the server answers with its queued batch in the SAME connection, then
    // closes. Trust gate on the accept side: only fingerprint-pinned peers
    // get a batch (untrusted pollers get an empty batch, still tracked as
    // presence). The server never dials out for this — it only replies.
    if kind == "poll" {
        let claimed = claimed_fingerprint(&first);
        note_peer(&state, addr, &first);
        crate::share::reverse::note_client_poll(&state, &claimed, now_ms());
        // Canonical peer id for the outbox (trusted id, else the claim).
        let peer_id = crate::share::reverse::resolve_poll_peer(&state, &claimed)
            .unwrap_or_else(|| claimed.clone());
        let batch = if crate::share::reverse::resolve_poll_peer(&state, &claimed).is_some() {
            let batch = crate::share::reverse::drain(&state, &peer_id);
            // Throttled: a held client polls at ~30 Hz while away.
            if !batch.is_empty() {
                static POLL_SERVE_LOG_AT_MS: std::sync::atomic::AtomicI64 =
                    std::sync::atomic::AtomicI64::new(0);
                let now = now_ms();
                if now.saturating_sub(POLL_SERVE_LOG_AT_MS.swap(now, std::sync::atomic::Ordering::SeqCst)) > 2_000 {
                    eprintln!("[share] poll serve {peer_id}: {} events", batch.len());
                }
            }
            batch
        } else {
            static POLL_DROP_LOG_AT_MS: std::sync::atomic::AtomicI64 =
                std::sync::atomic::AtomicI64::new(0);
            let now = now_ms();
            if now.saturating_sub(POLL_DROP_LOG_AT_MS.swap(now, std::sync::atomic::Ordering::SeqCst)) > 2_000 {
                eprintln!("[share] drop poll from untrusted peer {}", addr.ip());
            }
            Vec::new()
        };
        let presence = FramePresence::best_effort(&state);
        let _ = write_frame(&mut tls, &json!({
            "kind": "batch",
            "events": batch,
            "fingerprint": presence.fingerprint,
            "mode": presence.mode,
            "device": presence.device,
        })).await;
        let _ = shutdown_stream(&mut tls).await;
        return;
    }
    // The first frame may already be the payload: `send_input_event` /
    // `send_clipboard` open a fresh connection per frame. Run it through
    // the same inbound gate as every later frame.
    if apply_inbound_frame(&state, &first, addr) {
        note_peer(&state, addr, &first);
    }
    let mut calv = tokio::time::interval(Duration::from_secs(CALV_INTERVAL_SECS));
    calv.tick().await;
    loop {
        tokio::select! {
            _ = calv.tick() => {
                // Stamping our live (possibly random) server port lets any
                // server dial us for input/clipboard; presence never depends
                // on mDNS alone. Mode + device ride along so the peer's
                // same-mode warning tracks reality, not pair-time history.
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
                        if apply_inbound_frame(&state, &frame, addr) {
                            note_peer(&state, addr, &frame);
                        }
                    }
                    _ => break,
                }
            }
        }
    }
}

/// Apply one non-pairing inbound frame. Returns true when the caller
/// should tick presence (`note_peer`).
///
/// Inbound auth: only fingerprint-pinned peers may inject input or drive
/// the clipboard. Anything else is dropped + logged before it can touch
/// enigo or the OS clipboard; presence/hello frames from anyone return
/// true so they still tick (flagged `untrusted` inside [`note_peer`]).
fn apply_inbound_frame(state: &ShareState, frame: &serde_json::Value, addr: SocketAddr) -> bool {
    let kind = frame.get("kind").and_then(|v| v.as_str()).unwrap_or("");
    if kind == "input" {
        if !is_trusted_frame(state, frame) {
            eprintln!("[share] drop input from untrusted peer {}", addr.ip());
            return false;
        }
        if let Some(raw) = frame.get("event") {
            match serde_json::from_value::<crate::share::input::InputEvent>(raw.clone()) {
                Ok(ev) => {
                    let _ = crate::share::input::apply_remote_event(
                        state,
                        ev,
                        &claimed_fingerprint(frame),
                    );
                }
                Err(e) => eprintln!("[share] bad input event: {}", e),
            }
        }
        return true;
    }
    if kind == "clipboard" {
        if !is_trusted_frame(state, frame) {
            eprintln!("[share] drop clipboard from untrusted peer {}", addr.ip());
            return false;
        }
        let payload = frame.get("payload").cloned().unwrap_or(frame.clone());
        match serde_json::from_value::<crate::share::clipboard::ClipboardPayload>(payload) {
            Ok(payload) => {
                match crate::share::clipboard::apply_remote(state, &payload) {
                    Ok(true) => eprintln!(
                        "[share] clipboard applied seq={} kind={:?}",
                        payload.seq, payload.kind
                    ),
                    Ok(false) => {}
                    Err(e) => eprintln!("[share] clipboard apply failed: {}", e),
                }
                // TODO: emit `share:clipboard` to the frontend once
                // `handle_peer` owns an `AppHandle` (needs run_server
                // plumbing); for now the OS clipboard is the signal
                // and the history watcher records it.
            }
            Err(e) => eprintln!("[share] bad clipboard payload: {}", e),
        }
        return true;
    }
    if kind == "audio" {
        return crate::share::audio::apply_audio_frame(state, frame, addr);
    }
    // Remote input replays only on clients; servers drop it inside
    // `apply_remote_event`. Presence still ticks.
    true
}

/// Claimed sender fingerprint on an inbound frame (`fingerprint`, with
/// `fp` accepted as an alias for pairing-era frames). This is a claim,
/// not TLS-authenticated (the server uses `with_no_client_auth`), so
/// callers must gate it on [`ShareState::is_trusted`] before acting on
/// input/clipboard/audio kinds.
pub(crate) fn claimed_fingerprint(frame: &serde_json::Value) -> String {
    frame
        .get("fingerprint")
        .or_else(|| frame.get("fp"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string()
}

/// Inbound trust gate: only fingerprint-pinned peers may inject input or
/// drive the clipboard. Presence/hello frames from anyone still update
/// the peer list (flagged `untrusted` by [`note_peer`]).
fn is_trusted_frame(state: &ShareState, frame: &serde_json::Value) -> bool {
    state.is_trusted(&claimed_fingerprint(frame))
}

pub(crate) fn note_peer(state: &ShareState, addr: SocketAddr, frame: &serde_json::Value) {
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
    let fingerprint = field("fingerprint");
    let fp_alias = field("fp");
    let fingerprint = if fingerprint.is_empty() { fp_alias } else { fingerprint };
    // Presence from an unpinned fingerprint is kept for discovery but
    // flagged `untrusted` so the UI never treats it as paired. Trusted
    // (pinned) peers keep their claimed role.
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
    // Peer's live share mode (`mode` + `peer_mode`/`peerMode` aliases,
    // normalized to server/client/""). Frames that omit it (older builds,
    // audio batches) keep the stored value instead of clobbering it.
    let claimed_mode = {
        let raw = field("mode");
        let raw = if raw.is_empty() { field("peer_mode") } else { raw };
        let raw = if raw.is_empty() { field("peerMode") } else { raw };
        ShareMode::normalize_peer_mode(&raw)
    };
    // The peer's server port is automatic and changes on restart.
    // `addr.port()` is the ephemeral *source* port of this connection, so
    // only trust an explicit `port` field (calv carries the live one);
    // otherwise keep the stored/discovered port instead of an ephemeral.
    let claimed_port = frame.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    if let Some(peer) = inner.peers.iter_mut().find(|p| {
        p.id == id || (!fingerprint.is_empty() && p.fingerprint == fingerprint)
    }) {
        peer.last_seen = now;
        // The source IP is live-reachable (frames arrive from it), but a
        // user-picked or better-ranked dial IP wins: only switch when the
        // stored IP is loopback-worse than the source, or the stored IP
        // fell out of the candidate set entirely. Candidates accumulate
        // so the picker can offer every seen interface.
        if peer.addresses.is_empty() {
            peer.addresses = vec![peer.ip.clone()];
        }
        if !peer.addresses.contains(&ip) {
            peer.addresses.push(ip.clone());
            peer.addresses.sort_by_key(|c| (crate::share::discovery::rank_ip_str(c), c.clone()));
        }
        let stored_rank = crate::share::discovery::rank_ip_str(&peer.ip);
        let live_rank = crate::share::discovery::rank_ip_str(&ip);
        // Rescue placeholder dial IPs (loopback/link-local) when a
        // better-ranked live source arrives. A working LAN / Tailscale /
        // public dial IP — including a user-picked one — is never yanked
        // by inbound traffic; the live port (below) always wins.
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
            port: if claimed_port != 0 { claimed_port } else { addr.port() },
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            addresses: vec![ip],
        });
    }
    // A frame from a paired fingerprint refreshes the trusted entry's live
    // mode too, so `share_list_trusted` carries reality for the warning.
    if !claimed_mode.is_empty() && !fingerprint.is_empty() {
        if let Some(trusted_peer) = inner
            .trusted_peers
            .iter_mut()
            .find(|p| p.fingerprint == fingerprint || p.id == fingerprint)
        {
            trusted_peer.peer_mode = claimed_mode;
        }
    }
    // Stale eviction never drops the connected peer (active or controlled)
    // or a paired device: a quiet link must not remove the entry
    // `share_get_status` serves as the source of truth for the
    // Connected-now card (same guard as discovery's `remember_peers`).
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

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Record a manually added LAN peer (verified reachable by the caller).
/// Keeps the original `discovered_at` on refresh; returns the stored entry.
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
                peer.addresses.sort_by_key(|c| (crate::share::discovery::rank_ip_str(c), c.clone()));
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
        // Stale eviction never drops the connected peer (active or
        // controlled) or a paired device: a manual add must not remove the
        // entry `share_get_status` serves as the source of truth for the
        // Connected-now card (same guard as `remember_peers`/`note_peer`).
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
        if let Some(peer) = inner.peers.iter().find(|p| p.id == id) {
            return peer.clone();
        }
    }
    crate::share::state::PeerInfo {
        id: if fingerprint.is_empty() {
            format!("{ip}:{port}")
        } else {
            fingerprint.to_string()
        },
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

/// Send one input event to a pinned peer over a fresh TLS connection.
/// v1 opens a connection per event; batching is future work.
///
/// `presence` is our live sender identity, stamped on the frame so the
/// receiver can gate injection on [`ShareState::is_trusted`] and track our
/// live share mode. Frames without a trusted fingerprint are dropped
/// inbound.
pub async fn send_input_event(
    ip: &str,
    port: u16,
    fingerprint: &str,
    ev: &crate::share::input::InputEvent,
    presence: &FramePresence,
) -> Result<(), StableError> {
    let mut tls = connect_tls(ip, port, fingerprint, presence).await?;
    write_frame(&mut tls, &json!({
        "kind": "input",
        "event": ev,
        "fingerprint": presence.fingerprint,
        "mode": presence.mode,
        "device": presence.device,
    })).await?;
    // One-shot connection: `close_notify` first so the server's next read
    // sees a clean close instead of `UnexpectedEof`.
    shutdown_stream(&mut tls).await;
    Ok(())
}

/// Send one clipboard payload to a pinned peer over a fresh TLS
/// connection. Same per-frame connection model as [`send_input_event`].
/// `presence` is stamped on the frame for the inbound trust gate + live
/// mode tracking.
pub async fn send_clipboard(
    ip: &str,
    port: u16,
    fingerprint: &str,
    payload: &crate::share::clipboard::ClipboardPayload,
    presence: &FramePresence,
) -> Result<(), StableError> {
    let mut tls = connect_tls(ip, port, fingerprint, presence).await?;
    write_frame(&mut tls, &json!({
        "kind": "clipboard",
        "payload": payload,
        "fingerprint": presence.fingerprint,
        "mode": presence.mode,
        "device": presence.device,
    })).await?;
    // One-shot connection: `close_notify` first so the server's next read
    // sees a clean close instead of `UnexpectedEof`.
    shutdown_stream(&mut tls).await;
    Ok(())
}

/// Client-dialed pull: the controlled client dials its server with a `poll`
/// frame and reads back one `batch` frame with queued input events. This is
/// the steady-state direction (client->server dial, server reply only): the
/// server never opens an outbound input connection. Pairing stays
/// dial-either-way. Trust is pin-checked twice: TLS (`connect_tls`) plus the
/// server only answering pinned pollers (see `handle_peer`).
pub async fn client_poll_once(
    ip: &str,
    port: u16,
    fingerprint: &str,
    presence: &FramePresence,
) -> Result<Vec<crate::share::input::InputEvent>, StableError> {
    let mut tls = connect_tls(ip, port, fingerprint, presence).await?;
    write_frame(&mut tls, &json!({
        "kind": "poll",
        "fingerprint": presence.fingerprint,
        "mode": presence.mode,
        "device": presence.device,
        "port": presence.port,
    })).await?;
    let frame = tokio::time::timeout(Duration::from_secs(PEER_TIMEOUT_SECS), read_frame(&mut tls))
        .await
        .map_err(|_| {
            crate::error::StableError::new(
                crate::error::codes::INTERNAL,
                "share poll: server did not answer batch in time".to_string(),
            )
        })?
        .map_err(|e| {
            crate::error::StableError::new(
                crate::error::codes::INTERNAL,
                format!("share poll: batch read failed: {e}"),
            )
        })?;
    let _ = shutdown_stream(&mut tls).await;
    let events = frame
        .get("events")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let batch: Vec<crate::share::input::InputEvent> =
        serde_json::from_value(events).unwrap_or_default();
    Ok(batch)
}

/// TOFU probe: TLS-handshake with `ip:port`, capture the server SPKI
/// fingerprint without pinning. The caller verifies it via [`connect_tls`].
pub async fn fetch_peer_fingerprint(ip: &str, port: u16) -> Result<String, StableError> {
    use std::net::IpAddr;
    use std::str::FromStr;
    let fail = |what: &str| StableError::new(codes::INTERNAL, what.to_string());
    let addr_ip =
        IpAddr::from_str(ip.trim()).map_err(|_| fail("share probe: invalid ip address"))?;
    if port == 0 {
        return Err(fail("share probe: port must be 1-65535"));
    }
    let capture = Arc::new(CaptureVerifier {
        fingerprint: Mutex::new(None),
    });
    let config = rustls::ClientConfig::builder_with_provider(tls::crypto_provider())
        .with_protocol_versions(rustls::DEFAULT_VERSIONS)
        .map_err(|e| fail(&format!("share tls versions: {}", e)))?
        .dangerous()
        .with_custom_certificate_verifier(capture.clone())
        .with_no_client_auth();
    let connector = TlsConnector::from(Arc::new(config));
    let stream = tokio::time::timeout(
        Duration::from_secs(CONNECT_TIMEOUT_SECS),
        TcpStream::connect((addr_ip, port)),
    )
    .await
    .map_err(|_| fail(&format!("share probe: connect to {}:{} timed out after {}s (is Vault Share enabled on the other device? check same Wi-Fi/LAN and Windows Firewall)", ip.trim(), port, CONNECT_TIMEOUT_SECS)))?
    .map_err(|e| fail(&format!("share probe: connect to {}:{} failed: {}", ip.trim(), port, e)))?;
    tokio::time::timeout(
        Duration::from_secs(HANDSHAKE_TIMEOUT_SECS),
        connector.connect(
            rustls::pki_types::ServerName::IpAddress(addr_ip.into()),
            stream,
        ),
    )
    .await
    .map_err(|_| fail(&format!("share probe tls handshake with {}:{} timed out after {}s (the peer accepted TCP but stalled TLS)", ip.trim(), port, HANDSHAKE_TIMEOUT_SECS)))?
    .map_err(|e| fail(&format!("share probe tls handshake with {}:{} failed: {} (is Vault Share enabled there with the same app version? the port is automatic — allow the app, not a fixed port)", ip.trim(), port, e)))?;
    let captured = capture
        .fingerprint
        .lock()
        .map_err(|_| fail("share probe lock poisoned"))?
        .clone();
    captured.ok_or_else(|| fail("share probe: no server certificate"))
}

/// Accept-any-cert verifier that records the peer SPKI fingerprint.
/// Signature verification still runs the real check via [`tls`].
#[derive(Debug)]
struct CaptureVerifier {
    fingerprint: Mutex<Option<String>>,
}

impl rustls::client::danger::ServerCertVerifier for CaptureVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        use rustls::client::danger::ServerCertVerified;
        match tls::spki_fingerprint_of_cert(end_entity.as_ref()) {
            Ok(fp) => {
                if let Ok(mut slot) = self.fingerprint.lock() {
                    *slot = Some(fp);
                }
                Ok(ServerCertVerified::assertion())
            }
            Err(_) => Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::BadEncoding,
            )),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        tls::verify_peer_signature(message, cert.as_ref(), dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        tls::verify_peer_signature(message, cert.as_ref(), dss)
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        use rustls::SignatureScheme::*;
        vec![ECDSA_NISTP256_SHA256, ECDSA_NISTP384_SHA384, ED25519]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_from_untrusted_peer_is_dropped() {
        let state = ShareState::default();
        let addr: SocketAddr = "127.0.0.1:4000".parse().expect("test addr");
        let frame = serde_json::json!({
            "kind": "audio",
            "packets": ["AA=="],
            "fingerprint": "unpinned-peer",
        });
        assert!(!apply_inbound_frame(&state, &frame, addr));
        // Missing fingerprint is equally untrusted.
        let anon = serde_json::json!({"kind": "audio", "packets": ["AA=="]});
        assert!(!apply_inbound_frame(&state, &anon, addr));
    }

    fn block_on<F: std::future::Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(f)
    }

    /// Loopback TLS health: serve a fresh [`tls::generate_cert`] identity
    /// and dial it by IP (`127.0.0.1`, the SNI-as-IP path pairing uses for
    /// LAN addresses). Guards the provider/cipher/signature-suite path so a
    /// field `HandshakeFailure` points at the network or peer, not our stack.
    #[test]
    fn tls_roundtrip_on_loopback_ip() {
        block_on(async {
            let gen = tls::generate_cert().expect("generate_cert");
            let identity = Arc::new(ServerIdentity {
                cert_der: gen.cert_der,
                key_der: gen.key_der,
                fingerprint: gen.fingerprint.clone(),
            });
            let config = server_config(&identity).expect("server_config");
            let listener = TcpListener::bind(("127.0.0.1", 0u16))
                .await
                .expect("bind loopback");
            let port = listener.local_addr().expect("local addr").port();
            let acceptor = TlsAcceptor::from(config);
            let server = tokio::spawn(async move {
                // One handshake per client below (TOFU, then pinned).
                for _ in 0..2 {
                    let (stream, _) = listener.accept().await.expect("accept");
                    let mut server_tls = acceptor.accept(stream).await.expect("tls accept");
                    // `connect_tls` sends a hello frame, `connect_tofu`
                    // sends nothing: bounded read either way, then drop.
                    let _ = tokio::time::timeout(
                        Duration::from_millis(500),
                        read_frame(&mut server_tls),
                    )
                    .await;
                }
            });
            let (_tofu_stream, fp) = connect_tofu("127.0.0.1", port).await.expect("tofu handshake");
            assert_eq!(fp, identity.fingerprint);
            let presence = FramePresence {
                fingerprint: fp.clone(),
                mode: "client".to_string(),
                device: "test-pc".to_string(),
                port,
            };
            connect_tls("127.0.0.1", port, &fp, &presence)
                .await
                .expect("pinned handshake");
            server.await.expect("server task");
        });
    }

    /// P0 freeze backstop: a peer that accepts TCP then stalls TLS must not
    /// hold an Enter/Leave dial forever (the server already holds AWAY while
    /// the dial is in flight — both machines frozen, and no motion watchdog
    /// can fire because no motion was ever attempted). `connect_tls` bounds
    /// the handshake; the outer guard keeps a regression from hanging the
    /// suite (it fails instead).
    #[test]
    fn tls_handshake_stall_times_out() {
        block_on(async {
            let listener = TcpListener::bind(("127.0.0.1", 0u16))
                .await
                .expect("bind loopback");
            let port = listener.local_addr().expect("local addr").port();
            // Accept TCP and then never speak TLS (hold the socket open so
            // the client blocks in the handshake, not in TCP teardown).
            tokio::spawn(async move {
                if let Ok((_stream, _)) = listener.accept().await {
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
            });
            let fp = format!("v2:sha256:{}", "ab".repeat(32));
            let presence = FramePresence {
                fingerprint: fp.clone(),
                mode: "server".to_string(),
                device: "test-pc".to_string(),
                port,
            };
            let dial = tokio::time::timeout(
                Duration::from_secs(CONNECT_TIMEOUT_SECS + HANDSHAKE_TIMEOUT_SECS + 10),
                connect_tls("127.0.0.1", port, &fp, &presence),
            )
            .await
            .expect("regression guard: dial must resolve");
            let err = dial.expect_err("stalled handshake must fail, never hang");
            assert!(err.to_string().contains("timed out"), "unexpected: {err}");
        });
    }

    fn peer_state_with_trusted(fp: &str) -> ShareState {        let state = ShareState::default();
        {
            let mut inner = state.lock().expect("lock");
            inner.trusted_peers.push(crate::share::state::TrustedPeer {
                id: fp.to_string(),
                fingerprint: fp.to_string(),
                hostname: "peer-pc".to_string(),
                ip: "127.0.0.1".to_string(),
                first_seen: now_ms(),
                port: 51234,
                mouse_enabled: true,
                keyboard_enabled: true,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: None,
                addresses: vec!["127.0.0.1".to_string()],
                role_at_pair: "controlled".to_string(),
                peer_mode: String::new(),
            });
        }
        state
    }

    #[test]
    fn note_peer_tracks_live_mode_and_refreshes_trusted() {
        let state = peer_state_with_trusted("fp-peer");
        let addr: SocketAddr = "127.0.0.1:51234".parse().expect("test addr");
        // A calv from a paired peer in server mode records the live mode on
        // both the presence entry and the trusted entry.
        note_peer(
            &state,
            addr,
            &serde_json::json!({
                "kind": "calv",
                "ts": now_ms(),
                "port": 51234,
                "fingerprint": "fp-peer",
                "mode": "server",
                "device": "peer-pc",
            }),
        );
        {
            let inner = state.lock().expect("lock");
            let peer = inner.peers.iter().find(|p| p.fingerprint == "fp-peer").expect("presence peer");
            assert_eq!(peer.peer_mode, "server");
            assert_eq!(peer.role, "peer", "trusted presence keeps its role classifier");
            let trusted = inner.trusted_peers.iter().find(|p| p.fingerprint == "fp-peer").expect("trusted peer");
            assert_eq!(trusted.peer_mode, "server");
            assert_eq!(trusted.role_at_pair, "controlled", "pair-time role untouched");
        }
        // A frame that omits the mode (older build) keeps the stored value.
        note_peer(
            &state,
            addr,
            &serde_json::json!({"kind": "calv", "ts": now_ms(), "port": 51234, "fingerprint": "fp-peer", "device": "peer-pc"}),
        );
        assert_eq!(
            state.lock().expect("lock").peers.iter().find(|p| p.fingerprint == "fp-peer").expect("presence peer").peer_mode,
            "server",
            "omitted mode must not clobber the stored live mode"
        );
    }

    #[test]
    fn note_peer_never_evicts_connected_or_paired_peers() {
        let state = peer_state_with_trusted("fp-paired");
        let stale = now_ms() - PEER_STALE_MS - 1_000;
        {
            let mut inner = state.lock().expect("lock");
            inner.active_peer = Some("fp-active".to_string());
            inner.controlled_by = Some("fp-controller".to_string());
            for (id, fp) in [("fp-active", "fp-active"), ("fp-controller", "fp-controller"), ("fp-paired", "fp-paired"), ("gone", "")] {
                inner.peers.push(crate::share::state::PeerInfo {
                    id: id.to_string(),
                    hostname: id.to_string(),
                    ip: "127.0.0.1".to_string(),
                    fingerprint: fp.to_string(),
                    role: "peer".to_string(),
                    peer_mode: String::new(),
                    last_seen: stale,
                    discovered_at: stale,
                    port: 51234,
                    mouse_enabled: true,
                    keyboard_enabled: true,
                    clipboard_enabled: true,
                    audio_enabled: true,
                    layout_position: None,
                    addresses: vec!["127.0.0.1".to_string()],
                });
            }
        }
        let addr: SocketAddr = "127.0.0.1:60000".parse().expect("test addr");
        note_peer(&state, addr, &serde_json::json!({"kind": "hello", "v": 1, "fingerprint": "fp-fresh", "mode": "client", "device": "fresh-pc", "port": 51234}));
        let inner = state.lock().expect("lock");
        let ids: Vec<&str> = inner.peers.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&"fp-active"), "active peer kept: {ids:?}");
        assert!(ids.contains(&"fp-controller"), "controller kept: {ids:?}");
        assert!(ids.contains(&"fp-paired"), "paired peer kept: {ids:?}");
        assert!(ids.contains(&"fp-fresh"), "fresh hello kept: {ids:?}");
        assert!(!ids.contains(&"gone"), "stale unknown peer evicted: {ids:?}");
    }

    #[test]
    fn note_peer_keeps_better_dial_ip_but_takes_live_port() {
        let state = ShareState::default();
        {
            let mut inner = state.lock().expect("lock");
            inner.peers.push(crate::share::state::PeerInfo {
                id: "fp-peer".to_string(),
                hostname: "peer-pc".to_string(),
                ip: "192.168.1.20".to_string(),
                fingerprint: "fp-peer".to_string(),
                role: "lan".to_string(),
                peer_mode: String::new(),
                last_seen: now_ms(),
                discovered_at: now_ms(),
                port: 11111,
                mouse_enabled: true,
                keyboard_enabled: true,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: None,
                addresses: vec!["192.168.1.20".to_string()],
            });
        }
        // A frame arriving on loopback adds the candidate + takes the live
        // port, but must not downgrade the LAN dial IP.
        let addr: SocketAddr = "127.0.0.1:60000".parse().expect("test addr");
        note_peer(
            &state,
            addr,
            &serde_json::json!({"kind": "calv", "ts": now_ms(), "port": 51234, "fingerprint": "fp-peer", "mode": "server", "device": "peer-pc"}),
        );
        let inner = state.lock().expect("lock");
        let peer = inner.peers.iter().find(|p| p.fingerprint == "fp-peer").expect("presence peer");
        assert_eq!(peer.ip, "192.168.1.20", "worse-ranked source must not clobber the dial IP");
        assert_eq!(peer.port, 51234, "live port wins over stale");
        assert!(peer.addresses.contains(&"127.0.0.1".to_string()), "source IP joins candidates: {:?}", peer.addresses);
        assert!(peer.addresses.contains(&"192.168.1.20".to_string()));
    }

    #[test]
    fn note_peer_upgrades_loopback_dial_ip_to_lan_source() {
        let state = ShareState::default();
        {
            let mut inner = state.lock().expect("lock");
            inner.peers.push(crate::share::state::PeerInfo {
                id: "fp-peer".to_string(),
                hostname: "peer-pc".to_string(),
                ip: "127.0.0.1".to_string(),
                fingerprint: "fp-peer".to_string(),
                role: "lan".to_string(),
                peer_mode: String::new(),
                last_seen: now_ms(),
                discovered_at: now_ms(),
                port: 11111,
                mouse_enabled: true,
                keyboard_enabled: true,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: None,
                addresses: vec!["127.0.0.1".to_string()],
            });
        }
        let addr: SocketAddr = "192.168.1.20:60000".parse().expect("test addr");
        note_peer(
            &state,
            addr,
            &serde_json::json!({"kind": "calv", "ts": now_ms(), "port": 51234, "fingerprint": "fp-peer", "mode": "server", "device": "peer-pc"}),
        );
        let inner = state.lock().expect("lock");
        let peer = inner.peers.iter().find(|p| p.fingerprint == "fp-peer").expect("presence peer");
        assert_eq!(peer.ip, "192.168.1.20", "better-ranked live source upgrades a loopback dial IP");
        assert_eq!(peer.port, 51234);
    }

    #[test]
    fn note_manual_peer_never_evicts_connected_or_paired() {
        // Release hygiene (issue 5): a manual add must not evict the
        // connected peer or a paired device (same guard as
        // `remember_peers`/`note_peer`).
        let state = peer_state_with_trusted("fp-paired");
        let stale = now_ms() - PEER_STALE_MS - 1_000;
        {
            let mut inner = state.lock().expect("lock");
            inner.active_peer = Some("fp-active".to_string());
            inner.controlled_by = Some("fp-controller".to_string());
            for (id, fp) in [("fp-active", "fp-active"), ("fp-controller", "fp-controller"), ("fp-paired", "fp-paired"), ("gone", "")] {
                inner.peers.push(crate::share::state::PeerInfo {
                    id: id.to_string(),
                    hostname: id.to_string(),
                    ip: "127.0.0.1".to_string(),
                    fingerprint: fp.to_string(),
                    role: "peer".to_string(),
                    peer_mode: String::new(),
                    last_seen: stale,
                    discovered_at: stale,
                    port: 51234,
                    mouse_enabled: true,
                    keyboard_enabled: true,
                    clipboard_enabled: true,
                    audio_enabled: true,
                    layout_position: None,
                    addresses: vec!["127.0.0.1".to_string()],
                });
            }
        }
        note_manual_peer(&state, "192.168.1.99", 51234, "fp-manual");
        let inner = state.lock().expect("lock");
        let ids: Vec<&str> = inner.peers.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&"fp-active"), "active peer kept: {ids:?}");
        assert!(ids.contains(&"fp-controller"), "controller kept: {ids:?}");
        assert!(ids.contains(&"fp-paired"), "paired peer kept: {ids:?}");
        assert!(ids.contains(&"fp-manual"), "manual peer recorded: {ids:?}");
        assert!(!ids.contains(&"gone"), "stale unknown peer evicted: {ids:?}");
    }
}
