//! mTLS TCP transport for Vault Share: server accept loop, mTLS client,
//! length-prefixed JSON & binary frames, and a CALV keep-alive.

pub mod handlers;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ServerConfig};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio_rustls::{TlsAcceptor, TlsConnector};

use crate::error::{codes, StableError};
use crate::share::state::{ShareMode, ShareState, DEFAULT_SHARE_PORT};
use crate::share::tls::{self, AnyValidClientCertVerifier, PinVerifier, ServerIdentity};

pub use crate::share::frames::{
    frame_field, is_peer_closed_msg, read_frame, read_frame_timeout, shutdown_stream, write_frame,
    MAX_FRAME_BYTES,
};
pub use handlers::peer_cert_fingerprint;
pub(crate) use handlers::{note_manual_peer, note_peer};

pub const CALV_INTERVAL_SECS: u64 = 3;
pub const PEER_TIMEOUT_SECS: u64 = 9;
pub const CONNECT_TIMEOUT_SECS: u64 = 5;
pub const HANDSHAKE_TIMEOUT_SECS: u64 = 5;
pub const ENTER_DIAL_TIMEOUT_MS: u64 = 1_200;
pub const LEAVE_DIAL_TIMEOUT_MS: u64 = 800;
pub const PEER_STALE_MS: i64 = 30_000;

#[derive(Clone, Debug, Default)]
pub struct FramePresence {
    pub fingerprint: String,
    pub mode: String,
    pub device: String,
    pub port: u16,
}

impl FramePresence {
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

/// Start (or rebind) the mTLS server. When `port > 0`, tries `port` first then
/// OS-assigned random (`0`), then `24800` fallback. When `port == 0`, binds an
/// OS-assigned ephemeral port directly.
pub async fn start_server(state: ShareState, port: u16) -> Result<(), StableError> {
    {
        let mut inner = state.lock()?;
        let serving = inner.server_running.load(Ordering::SeqCst);
        let stopping = inner.server_stop.load(Ordering::SeqCst);
        if serving && !stopping && (port == 0 || inner.port == port) {
            return Ok(());
        }
        inner.server_stop.store(true, Ordering::SeqCst);
        if let Some(prev) = inner.server_shutdown.take() {
            let _ = prev.send(true);
        }
    }

    let identity = tls::ensure_identity(&state)?;
    let config = server_config(&identity)?;
    let (listener, actual) = bind_share_listener(port).await.map_err(|e| {
        StableError::new(
            codes::INTERNAL,
            format!(
                "share server bind failed (tried {} then random/{}): {}. Allow Project Vault through Windows Firewall (private networks).",
                port, DEFAULT_SHARE_PORT, e
            ),
        )
    })?;
    let stop = Arc::new(AtomicBool::new(false));
    let (tx, rx) = watch::channel(false);
    let gen = {
        let mut inner = state.lock()?;
        inner.port = actual;
        inner.server_stop = stop.clone();
        inner.server_shutdown = Some(tx);
        inner.server_running.store(false, Ordering::SeqCst);
        inner.server_gen = inner.server_gen.saturating_add(1);
        inner.session_epoch = inner.session_epoch.saturating_add(1).max(1);
        inner.server_gen
    };
    tokio::spawn(run_server(state.clone(), listener, config, stop, rx, gen));
    for _ in 0..20 {
        let running = state
            .lock()
            .map(|inner| inner.server_running.load(Ordering::SeqCst))
            .unwrap_or(false);
        if running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    Ok(())
}

/// Signal the active server loop to stop. Idempotent.
pub fn stop_server(state: &ShareState) -> Result<(), StableError> {
    let mut inner = state.lock()?;
    if let Some(prev) = inner.server_shutdown.take() {
        let _ = prev.send(true);
    }
    inner.server_stop.store(true, Ordering::SeqCst);
    inner.server_running.store(false, Ordering::SeqCst);
    Ok(())
}

/// mTLS client: connect to `ip:port`, pin-check server cert, present our
/// client cert, and send `hello`.
pub async fn connect_tls(
    ip: &str,
    port: u16,
    expected_fingerprint: &str,
    presence: &FramePresence,
    client_identity: Option<&ServerIdentity>,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, StableError> {
    let mut tls =
        connect_tls_stream(ip, port, expected_fingerprint, client_identity).await?;
    write_frame(
        &mut tls,
        &json!({
            "kind": "hello",
            "v": 2,
            "fingerprint": presence.fingerprint,
            "mode": presence.mode,
            "device": presence.device,
            "port": presence.port,
        }),
    )
    .await?;
    Ok(tls)
}

/// Open a persistent mTLS channel (`channel-hello`).
pub async fn open_channel(
    ip: &str,
    port: u16,
    expected_fingerprint: &str,
    presence: &FramePresence,
    client_identity: Option<&ServerIdentity>,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, StableError> {
    let mut tls =
        connect_tls_stream(ip, port, expected_fingerprint, client_identity).await?;
    write_frame(
        &mut tls,
        &json!({
            "kind": "channel-hello",
            "v": 2,
            "fingerprint": presence.fingerprint,
            "mode": presence.mode,
            "device": presence.device,
            "port": presence.port,
        }),
    )
    .await?;
    Ok(tls)
}

/// Open a persistent mTLS binary audio stream (`audio-stream`).
pub async fn open_audio_stream(
    ip: &str,
    port: u16,
    expected_fingerprint: &str,
    presence: &FramePresence,
    client_identity: Option<&ServerIdentity>,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, StableError> {
    let mut tls =
        connect_tls_stream(ip, port, expected_fingerprint, client_identity).await?;
    write_frame(
        &mut tls,
        &json!({
            "kind": "audio-stream",
            "v": 2,
            "fingerprint": presence.fingerprint,
            "mode": presence.mode,
            "device": presence.device,
            "port": presence.port,
        }),
    )
    .await?;
    Ok(tls)
}

pub(crate) async fn connect_tls_stream(
    ip: &str,
    port: u16,
    expected_fingerprint: &str,
    client_identity: Option<&ServerIdentity>,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, StableError> {
    use std::net::IpAddr;
    use std::str::FromStr;
    let fail = |what: &str| StableError::new(codes::INTERNAL, what.to_string());
    let addr_ip =
        IpAddr::from_str(ip.trim()).map_err(|_| fail("share connect: invalid ip address"))?;
    let verifier = Arc::new(PinVerifier::new(expected_fingerprint)?);
    let builder = ClientConfig::builder_with_provider(tls::crypto_provider())
        .with_protocol_versions(rustls::DEFAULT_VERSIONS)
        .map_err(|e| fail(&format!("share tls versions: {}", e)))?
        .dangerous()
        .with_custom_certificate_verifier(verifier);
    let config = match client_identity {
        Some(id) => {
            let cert = CertificateDer::from(id.cert_der.clone());
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(id.key_der.clone()));
            builder
                .with_client_auth_cert(vec![cert], key)
                .map_err(|e| fail(&format!("share tls client auth: {}", e)))?
        }
        None => builder.with_no_client_auth(),
    };
    let connector = TlsConnector::from(Arc::new(config));
    let stream = tokio::time::timeout(
        Duration::from_secs(CONNECT_TIMEOUT_SECS),
        TcpStream::connect((addr_ip, port)),
    )
    .await
    .map_err(|_| {
        fail(&format!(
            "share connect: connect to {}:{} timed out after {}s",
            ip.trim(),
            port,
            CONNECT_TIMEOUT_SECS
        ))
    })?
    .map_err(|e| fail(&format!("share connect to {}:{} failed: {}", ip.trim(), port, e)))?;
    let _ = stream.set_nodelay(true);
    let tls = tokio::time::timeout(
        Duration::from_secs(HANDSHAKE_TIMEOUT_SECS),
        connector.connect(ServerName::IpAddress(addr_ip.into()), stream),
    )
    .await
    .map_err(|_| {
        fail(&format!(
            "share tls handshake with {}:{} timed out after {}s",
            ip.trim(),
            port,
            HANDSHAKE_TIMEOUT_SECS
        ))
    })?
    .map_err(|e| {
        fail(&format!(
            "share tls handshake with {}:{} failed: {}",
            ip.trim(),
            port,
            e
        ))
    })?;
    Ok(tls)
}

/// TOFU connect for pairing: TLS-handshake with `ip:port` without pinning,
/// optionally presenting our client identity cert for channel-bound SAS pairing.
pub async fn connect_tofu(
    ip: &str,
    port: u16,
    client_identity: Option<&ServerIdentity>,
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
    let builder = ClientConfig::builder_with_provider(tls::crypto_provider())
        .with_protocol_versions(rustls::DEFAULT_VERSIONS)
        .map_err(|e| fail(&format!("share tls versions: {}", e)))?
        .dangerous()
        .with_custom_certificate_verifier(capture.clone());
    let config = match client_identity {
        Some(id) => {
            let cert = CertificateDer::from(id.cert_der.clone());
            let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(id.key_der.clone()));
            builder
                .with_client_auth_cert(vec![cert], key)
                .map_err(|e| fail(&format!("share tls client auth: {}", e)))?
        }
        None => builder.with_no_client_auth(),
    };
    let connector = TlsConnector::from(Arc::new(config));
    let stream = tokio::time::timeout(
        Duration::from_secs(CONNECT_TIMEOUT_SECS),
        TcpStream::connect((addr_ip, port)),
    )
    .await
    .map_err(|_| {
        fail(&format!(
            "share pairing: connect to {}:{} timed out after {}s",
            ip.trim(),
            port,
            CONNECT_TIMEOUT_SECS
        ))
    })?
    .map_err(|e| fail(&format!("share pairing: connect to {}:{} failed: {}", ip.trim(), port, e)))?;
    let _ = stream.set_nodelay(true);
    let tls = tokio::time::timeout(
        Duration::from_secs(HANDSHAKE_TIMEOUT_SECS),
        connector.connect(ServerName::IpAddress(addr_ip.into()), stream),
    )
    .await
    .map_err(|_| {
        fail(&format!(
            "share pairing: TLS handshake with {}:{} timed out after {}s",
            ip.trim(),
            port,
            HANDSHAKE_TIMEOUT_SECS
        ))
    })?
    .map_err(|e| {
        fail(&format!(
            "share pairing tls handshake with {}:{} failed: {}",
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

pub(crate) fn server_config(identity: &ServerIdentity) -> Result<Arc<ServerConfig>, StableError> {
    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_der.clone()));
    ServerConfig::builder_with_provider(tls::crypto_provider())
        .with_protocol_versions(rustls::DEFAULT_VERSIONS)
        .map_err(|e| StableError::new(codes::INTERNAL, format!("share tls versions: {}", e)))?
        .with_client_cert_verifier(Arc::new(AnyValidClientCertVerifier))
        .with_single_cert(vec![cert], key)
        .map(Arc::new)
        .map_err(|e| StableError::new(codes::INTERNAL, format!("share tls config: {}", e)))
}

async fn run_server(
    state: ShareState,
    listener: TcpListener,
    config: Arc<ServerConfig>,
    stop: Arc<AtomicBool>,
    mut shutdown_rx: watch::Receiver<bool>,
    gen: u64,
) {
    if let Ok(inner) = state.lock() {
        if inner.server_gen == gen {
            inner.server_running.store(true, Ordering::SeqCst);
        }
    }
    let acceptor = TlsAcceptor::from(config);
    loop {
        if stop.load(Ordering::SeqCst) || *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, addr)) => {
                        let _ = stream.set_nodelay(true);
                        let task_state = state.clone();
                        let task_acceptor = acceptor.clone();
                        tokio::spawn(async move {
                            handlers::handle_peer(task_state, task_acceptor, stream, addr).await;
                        });
                    }
                    Err(e) => eprintln!("[share] accept failed: {}", e),
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = wait_for_stop(&stop) => break,
        }
    }
    if let Ok(inner) = state.lock() {
        // Only clear server_running if we are still the latest server generation.
        if inner.server_gen == gen {
            inner.server_running.store(false, Ordering::SeqCst);
        }
    }
}

async fn wait_for_stop(stop: &AtomicBool) {
    while !stop.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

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
                    let actual = listener.local_addr().map(|a| a.port()).unwrap_or(port);
                    return Ok((listener, actual));
                }
                Err(e) => {
                    attempt += 1;
                    if attempt > 6 {
                        last_err = Some(e);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "share bind failed")
    }))
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub async fn send_input_event(
    ip: &str,
    port: u16,
    fingerprint: &str,
    ev: &crate::share::input::InputEvent,
    presence: &FramePresence,
    client_identity: Option<&ServerIdentity>,
) -> Result<(), StableError> {
    let mut tls = connect_tls(ip, port, fingerprint, presence, client_identity).await?;
    write_frame(
        &mut tls,
        &json!({
            "kind": "input",
            "event": ev,
            "fingerprint": presence.fingerprint,
            "mode": presence.mode,
            "device": presence.device,
        }),
    )
    .await?;
    shutdown_stream(&mut tls).await;
    Ok(())
}

pub async fn send_clipboard(
    ip: &str,
    port: u16,
    fingerprint: &str,
    payload: &crate::share::clipboard::ClipboardPayload,
    presence: &FramePresence,
    client_identity: Option<&ServerIdentity>,
) -> Result<(), StableError> {
    let mut tls = connect_tls(ip, port, fingerprint, presence, client_identity).await?;
    write_frame(
        &mut tls,
        &json!({
            "kind": "clipboard",
            "payload": payload,
            "fingerprint": presence.fingerprint,
            "mode": presence.mode,
            "device": presence.device,
        }),
    )
    .await?;
    shutdown_stream(&mut tls).await;
    Ok(())
}

pub async fn client_poll_once(
    ip: &str,
    port: u16,
    fingerprint: &str,
    presence: &FramePresence,
    client_identity: Option<&ServerIdentity>,
) -> Result<Vec<crate::share::input::InputEvent>, StableError> {
    let mut tls = connect_tls(ip, port, fingerprint, presence, client_identity).await?;
    write_frame(
        &mut tls,
        &json!({
            "kind": "poll",
            "fingerprint": presence.fingerprint,
            "mode": presence.mode,
            "device": presence.device,
            "port": presence.port,
        }),
    )
    .await?;
    let frame = tokio::time::timeout(Duration::from_secs(PEER_TIMEOUT_SECS), read_frame(&mut tls))
        .await
        .map_err(|_| {
            StableError::new(
                codes::INTERNAL,
                "share poll: server did not answer batch in time".to_string(),
            )
        })?
        .map_err(|e| StableError::new(codes::INTERNAL, format!("share poll: batch read failed: {e}")))?;
    shutdown_stream(&mut tls).await;
    let events = frame
        .get("events")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let batch: Vec<crate::share::input::InputEvent> =
        serde_json::from_value(events).unwrap_or_default();
    Ok(batch)
}

pub async fn fetch_peer_fingerprint(ip: &str, port: u16) -> Result<String, StableError> {
    let (_tls, fp) = connect_tofu(ip, port, None).await?;
    Ok(fp)
}

#[derive(Debug)]
struct CaptureVerifier {
    fingerprint: Mutex<Option<String>>,
}

impl rustls::client::danger::ServerCertVerifier for CaptureVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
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
        cert: &CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        tls::verify_peer_signature(message, cert.as_ref(), dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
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
#[path = "net_tests.rs"]
mod tests;
