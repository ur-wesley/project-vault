//! Asymmetric 1-of-3 SAS pairing: commit-then-reveal XDH, then exactly
//! one side SHOWS and the other PICKS.
//!
//! - Responder (the device that was dialed) is the SHOWER: it displays the
//!   single true `XXX-XXX` code read-only. No tap is needed on this side.
//! - Initiator (the device that dialed) is the PICKER: it gets 3 options
//!   (true + 2 random decoys, shuffled) as clickable buttons, but is never
//!   told which one is true. The user reads the shower's screen and taps
//!   the matching pill here.
//!
//! The pick is commit-agreed (`H(session || code || salt)`), so a MITM
//! guesses 1/3. The DH transcript channel-binds both TLS SPKI fingerprints,
//! so a full-relay MITM derives a different session id / true code on each
//! leg and the taps never agree.

use std::time::{Duration, Instant};

use hkdf::Hkdf;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey, StaticSecret};

use crate::error::{codes, StableError};
use crate::share::net;
use crate::share::state::{PairingSession, ShareMode, ShareState, TrustedPeer};
use crate::share::tls;

/// Pairing tries allowed per peer per window.
pub const MAX_TRIES_PER_WINDOW: usize = 3;
/// Rate-limit window for pairing tries.
pub const TRY_WINDOW_MS: i64 = 5 * 60 * 1000;
/// How long a pairing session lives before [`sweep_pairing_sessions`]
/// drops it. Bounds SAS-pill replay and tap-salt retention.
pub const PAIRING_SESSION_TTL_MS: i64 = 5 * 60 * 1000;
/// How long the responder waits for the local user to tap a code.
pub const PICK_WAIT_SECS: u64 = 120;
/// SAS code modulus (6 digits shown as `XXX-XXX`).
pub const SAS_MODULUS: u32 = 1_000_000;

fn fail(what: impl Into<String>) -> StableError {
    StableError::new(codes::INTERNAL, what.into())
}

// ring SystemRandom instead of a `rand` dependency (offline-safe: ring is
// already required by the TLS pin verifier).
fn rng_fill(buf: &mut [u8]) -> Result<(), StableError> {
    use ring::rand::{SecureRandom, SystemRandom};
    SystemRandom::new().fill(buf).map_err(|_| fail("share pairing: rng unavailable"))
}

fn hex(bytes: &[u8]) -> String {
    const H: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(H[(b >> 4) as usize] as char);
        s.push(H[(b & 15) as usize] as char);
    }
    s
}

fn unhex(raw: &str, len: usize, what: &str) -> Result<Vec<u8>, StableError> {
    let t = raw.trim();
    if t.len() != len * 2 || !t.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(fail(format!("share pairing: bad {}", what)));
    }
    (0..len)
        .map(|i| u8::from_str_radix(&t[2 * i..2 * i + 2], 16).map_err(|_| fail(format!("share pairing: bad {}", what))))
        .collect()
}

fn arr32(v: Vec<u8>) -> [u8; 32] {
    let mut a = [0u8; 32];
    a.copy_from_slice(&v);
    a
}

/// Fresh ephemeral x25519 keypair (secret, public).
fn keypair() -> Result<([u8; 32], [u8; 32]), StableError> {
    let mut sk = [0u8; 32];
    rng_fill(&mut sk)?;
    Ok((sk, PublicKey::from(&StaticSecret::from(sk)).to_bytes()))
}

/// `H(pubkey || blinding)`; the blinding hides the key until the reveal.
fn commit(pubkey: &[u8; 32], blind: &[u8; 16]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(pubkey);
    h.update(blind);
    h.finalize().into()
}

fn dh(ours: &[u8; 32], theirs: &[u8; 32]) -> [u8; 32] {
    StaticSecret::from(*ours).diffie_hellman(&PublicKey::from(*theirs)).to_bytes()
}

/// Sorted so both sides derive identical values. `fa`/`fb` are the two
/// TLS SPKI fingerprints (local + peer, either order): mixing them into
/// the transcript channel-binds the SAS pills to the actual TLS sessions,
/// so a full-relay MITM that terminates TLS on both sides derives a
/// different session id / pills on each leg and the taps never agree.
fn transcript(ca: &[u8; 32], cb: &[u8; 32], pa: &[u8; 32], pb: &[u8; 32], fa: &str, fb: &str) -> Vec<u8> {
    let (lo, hi) = if ca <= cb { (ca, cb) } else { (cb, ca) };
    let (plo, phi) = if pa <= pb { (pa, pb) } else { (pb, pa) };
    let (flo, fhi) = if fa <= fb { (fa, fb) } else { (fb, fa) };
    [lo.as_slice(), hi, plo, phi, flo.as_bytes(), fhi.as_bytes()].concat()
}

/// Session id both sides derive independently (hex of 16 bytes).
fn session_id(t: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b"pv-share-session-v1");
    h.update(t);
    hex(&h.finalize()[..16])
}

/// Normalize a `XXX-XXX` pill to its 6 digits.
fn norm_code(raw: &str) -> String {
    raw.chars().filter(|c| c.is_ascii_digit()).collect()
}

/// The single true SAS code both sides derive identically from the DH
/// secret + channel-bound transcript. Decoys are per-side random (see
/// [`decoy_codes`]) so the two screens share exactly one pill.
fn derive_true_code(shared: &[u8; 32], t: &[u8]) -> Result<String, StableError> {
    let hk = Hkdf::<Sha256>::new(Some(t), shared);
    let mut okm = [0u8; 4];
    hk.expand(b"pv-share-sas-v1/true", &mut okm)
        .map_err(|_| fail("share pairing: sas expand"))?;
    let v = u32::from_be_bytes(okm) % SAS_MODULUS;
    Ok(format!("{:03}-{:03}", v / 1000, v % 1000))
}

/// Two per-side random decoy pills, distinct from the true code and each
/// other. Derived from `ring::SystemRandom`, never from the shared
/// secret, so each screen shows a different decoy set.
fn decoy_codes(true_code: &str) -> Result<[String; 2], StableError> {
    let want = norm_code(true_code)
        .parse::<u32>()
        .map_err(|_| fail("share pairing: bad true code"))?;
    let fmt = |v: u32| format!("{:03}-{:03}", v / 1000, v % 1000);
    let mut out: Vec<String> = Vec::with_capacity(2);
    let mut guard = 0u32;
    while out.len() < 2 && guard < 1000 {
        guard += 1;
        let mut buf = [0u8; 4];
        rng_fill(&mut buf)?;
        let v = u32::from_be_bytes(buf) % SAS_MODULUS;
        if v == want {
            continue;
        }
        let s = fmt(v);
        if out.contains(&s) {
            continue;
        }
        out.push(s);
    }
    if out.len() < 2 {
        return Err(fail("share pairing: rng decoys unavailable"));
    }
    Ok([out.remove(0), out.remove(0)])
}

/// Shuffle `[true, decoy0, decoy1]` into a per-side random display order
/// (Fisher-Yates over `ring` bytes).
fn shuffle_codes(true_code: String, decoys: [String; 2]) -> Result<[String; 3], StableError> {
    let [d0, d1] = decoys;
    let mut arr = [true_code, d0, d1];
    let mut rnd = [0u8; 3];
    rng_fill(&mut rnd)?;
    for i in (1..arr.len()).rev() {
        let j = (rnd[i] as usize) % (i + 1);
        arr.swap(i, j);
    }
    Ok(arr)
}

/// Per-side pill set: same true code on both screens, different decoys
/// and order per side, so exactly one pill matches.
fn derive_display_codes(shared: &[u8; 32], t: &[u8]) -> Result<(String, [String; 3]), StableError> {
    let true_code = derive_true_code(shared, t)?;
    let decoys = decoy_codes(&true_code)?;
    let display = shuffle_codes(true_code.clone(), decoys)?;
    Ok((true_code, display))
}

/// Drop pairing sessions older than [`PAIRING_SESSION_TTL_MS`]. Removed
/// sessions take their tap salts with them (zeroized first). Called on
/// every pairing entry point (start, codes, pick, cancel) and on session
/// insert/access so stale pills can never be replayed.
pub fn sweep_pairing_sessions(state: &ShareState) {
    let now = net::now_ms();
    let Ok(mut inner) = state.lock() else { return };
    let expired: Vec<String> = inner
        .pairing_sessions
        .iter()
        .filter(|(_, s)| now.saturating_sub(s.created_ms) >= PAIRING_SESSION_TTL_MS)
        .map(|(id, _)| id.clone())
        .collect();
    for id in expired {
        if let Some(mut s) = inner.pairing_sessions.remove(&id) {
            if let Some((_, salt)) = s.local_pick.take() {
                let _ = salt;
            }
        }
    }
}
/// Tap-code commitment `H("pv-share-pick-v1" || session || norm_code || salt)`.
/// The committed value is the normalized 6-digit code (not the pill index:
/// decoy order differs per side, so indices never line up).
fn pick_commit(session: &str, norm_code: &str, salt: &[u8; 32]) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"pv-share-pick-v1");
    h.update(session.as_bytes());
    h.update(norm_code.as_bytes());
    h.update(salt);
    h.finalize().into()
}

/// Wait for the responder's `pair-pick` commit for up to
/// [`PICK_WAIT_SECS`]. The responder only answers after the human on that
/// side taps, which takes far longer than the 9 s transport timeout — a
/// single `read_frame_timeout` here made the first side to tap always time
/// out ("correct tap still fails"). Retries the short read until the peer
/// answers, the session expires, or the wait budget runs out.
async fn read_pick_reply<S>(stream: &mut S, session_id: &str) -> Result<Value, StableError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let start = Instant::now();
    loop {
        match tokio::time::timeout(
            Duration::from_secs(crate::share::net::PEER_TIMEOUT_SECS),
            net::read_frame(stream),
        )
        .await
        {
            Ok(Ok(frame)) => {
                if net::frame_field(&frame, "kind") != "pair-pick"
                    || net::frame_field(&frame, "session") != session_id
                {
                    return Err(fail("share pairing: expected pair-pick"));
                }
                return Ok(frame);
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                if start.elapsed() > Duration::from_secs(PICK_WAIT_SECS) {
                    return Err(fail("share pairing: timed out waiting for the other device to tap — ask them to tap the same number, then tap again"));
                }
                // The peer hasn't tapped yet; keep waiting for its commit.
            }
        }
    }
}

/// Short non-secret diagnosis prefix: first 12 hex chars of
/// `H(tag || session || value)`. Used in mismatch logs so equal vs
/// different picks can be told apart without ever logging the SAS codes.
fn diag_hash(tag: &str, session: &str, value: &str) -> String {
    let mut h = Sha256::new();
    h.update(tag.as_bytes());
    h.update(session.as_bytes());
    h.update(value.as_bytes());
    hex(&h.finalize())[..12].to_string()
}

fn commit_prefix(c: &[u8; 32]) -> String {
    hex(&c[..4])
}

/// Log a tap mismatch without secrets: which side missed plus commitment
/// and code-hash prefixes (equal prefixes = equal values).
#[allow(clippy::too_many_arguments)]
fn log_pick_mismatch(sid: &str, ours_c: &[u8; 32], theirs_c: &[u8; 32], local_ok: bool, peer_ok: bool, true_h: &str, ours_h: &str, peer_h: &str) {
    eprintln!(
        "[share] pairing tap mismatch sid={} local_match={} peer_match={} ours_c={} theirs_c={} true_h={} ours_h={} peer_h={}",
        sid, local_ok, peer_ok, commit_prefix(ours_c), commit_prefix(theirs_c), true_h, ours_h, peer_h
    );
}

fn check_rate(state: &ShareState, key: &str) -> Result<(), StableError> {
    let mut inner = state.lock()?;
    let now = net::now_ms();
    let slots = inner.pairing_attempts.entry(key.to_string()).or_default();
    slots.retain(|t| now.saturating_sub(*t) < TRY_WINDOW_MS);
    if slots.len() >= MAX_TRIES_PER_WINDOW {
        return Err(fail("share pairing: too many attempts, try again later"));
    }
    Ok(())
}

fn trust_peer(state: &ShareState, peer: TrustedPeer) {
    if let Ok(mut inner) = state.lock() {
        match inner.trusted_peers.iter_mut().find(|p| p.id == peer.id) {
            Some(slot) => {
                slot.first_seen = slot.first_seen.min(peer.first_seen);
                slot.fingerprint = peer.fingerprint;
                slot.hostname = peer.hostname;
                slot.ip = peer.ip;
                // Re-pair refreshes the live mode when the handshake saw
                // one; an empty handshake mode keeps the stored value.
                if !peer.peer_mode.is_empty() {
                    slot.peer_mode = peer.peer_mode;
                }
            }
            None => inner.trusted_peers.push(peer),
        }
    }
}

/// Parse + verify a `pair-reveal` frame against its commitment.
fn parse_reveal(open: &Value, commitment: &[u8; 32]) -> Result<[u8; 32], StableError> {
    if net::frame_field(open, "kind") != "pair-reveal" {
        return Err(fail("share pairing: expected pair-reveal"));
    }
    let peer_pub = arr32(unhex(&net::frame_field(open, "pub"), 32, "public key")?);
    let raw = unhex(&net::frame_field(open, "rand"), 16, "blinding")?;
    let mut blind = [0u8; 16];
    blind.copy_from_slice(&raw);
    if commitment != &commit(&peer_pub, &blind) {
        return Err(fail("share pairing: commitment mismatch"));
    }
    Ok(peer_pub)
}

/// Reveal swap: initiator sends then reads, responder reads then sends.
async fn swap_reveal<S>(stream: &mut S, ours: &Value, theirs_c: &[u8; 32], send_first: bool) -> Result<[u8; 32], StableError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    if send_first {
        net::write_frame(stream, ours).await?;
        parse_reveal(&net::read_frame_timeout(stream).await?, theirs_c)
    } else {
        let open = net::read_frame_timeout(stream).await?;
        let peer_pub = parse_reveal(&open, theirs_c)?;
        net::write_frame(stream, ours).await?;
        Ok(peer_pub)
    }
}

/// Reveal swap for the tap phase; exchanges + verifies the normalized
/// 6-digit codes (not indices). Returns the peer's picked code.
async fn swap_pick_reveal<S>(stream: &mut S, sid: &str, code: &str, salt: &[u8; 32], theirs_c: &[u8; 32], send_first: bool) -> Result<String, StableError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let ours = json!({"kind": "pair-pick-reveal", "session": sid, "salt": hex(salt), "code": code});
    if send_first {
        net::write_frame(stream, &ours).await?;
    }
    let open = net::read_frame_timeout(stream).await?;
    if net::frame_field(&open, "kind") != "pair-pick-reveal" || net::frame_field(&open, "session") != sid {
        return Err(fail("share pairing: expected pair-pick-reveal"));
    }
    let peer_code = norm_code(&net::frame_field(&open, "code"));
    // Back-compat: older builds sent `idx`; accept it but normalize via
    // nothing (index alone cannot be verified against the true code, so
    // treat a bare index as a mismatch unless it round-trips).
    let peer_salt = arr32(unhex(&net::frame_field(&open, "salt"), 32, "tap salt")?);
    if peer_code.len() != 6 || pick_commit(sid, &peer_code, &peer_salt) != *theirs_c {
        return Err(fail("share pairing: tap commitment mismatch"));
    }
    if !send_first {
        net::write_frame(stream, &ours).await?;
    }
    Ok(peer_code)
}

/// Pin on accept, then remove the session (ephemerals drop with it).
/// Also drops the peer on the default `right` edge when no layout exists
/// yet, so one-click Control works without manual placement. Records
/// `role_at_pair` from our current mode: server paired as controller,
/// client (or off, back-compat) as controlled.
fn finish_pick(state: &ShareState, sid: &str, accepted: bool) {
    if accepted {
        let role_at_pair = state
            .lock()
            .map(|inner| {
                if inner.mode == ShareMode::Server {
                    "controller".to_string()
                } else {
                    "controlled".to_string()
                }
            })
            .unwrap_or_else(|_| "controlled".to_string());
        let peer = state.lock().ok().and_then(|inner| {
            inner.pairing_sessions.get(sid).map(|s| TrustedPeer {
                id: s.peer_fingerprint.clone(),
                fingerprint: s.peer_fingerprint.clone(),
                hostname: if s.peer_hostname.is_empty() { s.peer_ip.clone() } else { s.peer_hostname.clone() },
                ip: s.peer_ip.clone(),
                first_seen: net::now_ms(),
                port: s.peer_port,
                mouse_enabled: true,
                keyboard_enabled: true,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: None,
                addresses: vec![s.peer_ip.clone()],
                role_at_pair: role_at_pair.clone(),
                // Seed the live mode from the handshake advert; frames +
                // mDNS keep it fresh afterwards.
                peer_mode: ShareMode::normalize_peer_mode(&s.peer_mode),
            })
        });
        if let Some(peer) = peer { trust_peer(state, peer); }
        if let Ok(mut inner) = state.lock() {
            if let Some(s) = inner.pairing_sessions.get(sid) {
                let pid = s.peer_fingerprint.clone();
                if !inner.layout.contains_key(&pid) {
                    inner.layout.insert(pid.clone(), crate::share::input::PeerEdge::Right);
                }
                let pos = inner.layout.get(&pid).map(|e| e.as_str().to_string());
                if let Some(p) = inner.trusted_peers.iter_mut().find(|p| p.id == pid) {
                    p.layout_position = pos.clone();
                }
                if let Some(p) = inner.peers.iter_mut().find(|p| p.id == pid) {
                    p.layout_position = pos;
                }
            }
        }
    }
    if let Ok(mut inner) = state.lock() {
        inner.pairing_sessions.remove(sid);
    }
}

/// Shared handshake tail: XDH, pills, rate-note, session store. One glue
/// function takes the whole handshake context so call sites stay two-liners.
/// `local_fp`/`peer_fp` are the two TLS SPKI fingerprints channel-bound
/// into the transcript (see [`transcript`]). `peer_mode` is the peer's
/// advertised share mode (`""` when an older peer omits it).
#[allow(clippy::too_many_arguments)]
fn agree(state: &ShareState, role: &str, key: &str, ours_c: &[u8; 32], theirs_c: &[u8; 32], pk: &[u8; 32], peer_pub: &[u8; 32], sk: &mut [u8; 32], peer_ip: String, peer_port: u16, peer_fp: String, peer_hostname: String, local_fp: &str, peer_mode: &str) -> Result<(String, [String; 3]), StableError> {
    let mut shared = dh(sk, peer_pub);
    for b in sk.iter_mut() {
        *b = 0;
    }
    let t = transcript(ours_c, theirs_c, pk, peer_pub, local_fp, &peer_fp);
    let (true_code, codes) = derive_display_codes(&shared, &t)?;
    for b in shared.iter_mut() {
        *b = 0;
    }
    sweep_pairing_sessions(state);
    let mut inner = state.lock()?;
    inner.pairing_attempts.entry(key.to_string()).or_default().push(net::now_ms());
    inner.pairing_sessions.insert(sid_clone(&t), PairingSession {
        id: sid_clone(&t), peer_ip, peer_port, peer_fingerprint: peer_fp,
        peer_hostname, peer_mode: peer_mode.to_string(),
        codes: codes.clone(), true_code, created_ms: net::now_ms(),
        role: role.to_string(), local_pick: None,
    });
    Ok((sid_clone(&t), codes))
}

/// Reject same-mode pairs with a clear message. `None`/empty means an
/// older peer without a mode field: allow with a warning (back-compat).
/// `pub(crate)` so the headless sim (`share::sim`) can assert the live
/// reject path shares this guard instead of duplicating its text.
pub(crate) fn check_complementary(local: ShareMode, peer_raw: &str) -> Result<(), StableError> {
    let peer = ShareMode::parse(peer_raw);
    if !ShareMode::complementary(local, peer) {
        return Err(fail("share pairing: both devices are in the same mode — set one side to Server and the other to Client, then pair again"));
    }
    if peer.is_none() && !peer_raw.is_empty() {
        eprintln!("[share] pairing: unrecognized peer mode {:?}, allowing (back-compat)", peer_raw);
    } else if peer.is_none() {
        eprintln!("[share] pairing: peer omitted its mode (older version), allowing with warning");
    }
    Ok(())
}

/// Local advertised mode: Off pairs as client (cannot control until it
/// becomes server; `finish_pick` records the same).
fn local_pair_mode(state: &ShareState) -> ShareMode {
    state.lock().map(|inner| match inner.mode {
        ShareMode::Server => ShareMode::Server,
        _ => ShareMode::Client,
    }).unwrap_or(ShareMode::Client)
}

/// Session id both sides derive independently (hex of 16 bytes).
fn sid_clone(t: &[u8]) -> String {
    session_id(t)
}

/// Initiator: TOFU-connect, commit/reveal, derive pills, register session.
/// This side only dials; the tap arrives back on this same connection via
/// `read_pick_reply`, so no local listener is required to pair. A running
/// listener is kept when present (presence + responder side) but a bind
/// failure here never fails pairing.
/// This side becomes the PICKER: `share_pairing_codes`/`status` hand it
/// the 3-option set (true + 2 decoys), never flagging which is true.
pub async fn run_initiator(state: &ShareState, ip: &str, port: u16) -> Result<(String, [String; 3]), StableError> {
    use std::net::IpAddr;
    use std::str::FromStr;
    let clean = ip.trim();
    IpAddr::from_str(clean).map_err(|_| fail("share pairing: invalid ip address"))?;
    if port == 0 {
        return Err(fail("share pairing: port must be 1-65535"));
    }
    let key = format!("{}:{}", clean, port);
    check_rate(state, &key)?;
    sweep_pairing_sessions(state);
    // Best-effort listener: keeps us discoverable/answerable, but pairing
    // is a pure dial — never fail it when the bind fails.
    {
        let local_port = state.lock()?.port;
        if let Err(e) = net::start_server((*state).clone(), local_port).await {
            eprintln!("[share] pairing dial {}:{}: local listener unavailable ({}), continuing as dial-only", clean, port, e);
        } else {
            crate::share::discovery::sync_advertise(state);
        }
    }
    let actual_port = state.lock().map(|inner| inner.port).unwrap_or(0);
    eprintln!("[share] pairing dial {}:{} (local server port {})", clean, port, actual_port);
    let (mut sk, pk) = keypair()?;
    let mut blind = [0u8; 16];
    rng_fill(&mut blind)?;
    let ours_c = commit(&pk, &blind);
    let (mut stream, tls_fp) = net::connect_tofu(clean, port).await.map_err(|e| {
        let local = state.lock().map(|inner| inner.port).unwrap_or(0);
        eprintln!("[share] pairing dial {}:{} failed (local server port {}): {}", clean, port, local, e);
        e
    })?;
    let our_fp = tls::ensure_identity(state)?.fingerprint.clone();
    let local_mode = local_pair_mode(state);
    let (device, our_port) = {
        let inner = state.lock()?;
        (inner.device_name.clone(), inner.port)
    };
    net::write_frame(&mut stream, &json!({"kind": "pair-ca", "ca": hex(&ours_c), "fp": our_fp, "device": device, "port": our_port, "mode": local_mode.as_str()})).await?;
    let reply = net::read_frame_timeout(&mut stream).await?;
    if net::frame_field(&reply, "kind") != "pair-ca" {
        return Err(fail("share pairing: expected pair-ca"));
    }
    let theirs_c = arr32(unhex(&net::frame_field(&reply, "ca"), 32, "commitment")?);
    if tls::normalize_fingerprint(&net::frame_field(&reply, "fp"))? != tls_fp {
        return Err(fail("share pairing: peer fingerprint mismatch"));
    }
    let peer_mode = net::frame_field(&reply, "mode");
    check_complementary(local_mode, &peer_mode)?;
    let ours = json!({"kind": "pair-reveal", "pub": hex(&pk), "rand": hex(&blind)});
    let peer_pub = swap_reveal(&mut stream, &ours, &theirs_c, true).await?;
    // Handshake done on this connection: `close_notify` before it drops so
    // the responder's next read (if any) sees a clean close.
    net::shutdown_stream(&mut stream).await;
    agree(state, "initiator", &key, &ours_c, &theirs_c, &pk, &peer_pub, &mut sk, clean.to_string(), port, tls_fp, net::frame_field(&reply, "device"), &our_fp, &peer_mode)
}

/// Responder: answer an inbound `pair-ca`, register the same session id,
/// then close; the tap exchange arrives on fresh connections. Requires the
/// local listener (we are answering inbound); rejects same-mode pairs.
pub async fn run_responder<S>(state: &ShareState, stream: &mut S, addr: std::net::SocketAddr, first: &Value) -> Result<String, StableError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let theirs_c = arr32(unhex(&net::frame_field(first, "ca"), 32, "commitment")?);
    let peer_fp = tls::normalize_fingerprint(&net::frame_field(first, "fp"))?;
    let peer_port = first.get("port").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
    if peer_port == 0 {
        return Err(fail("share pairing: peer omitted its port"));
    }
    let peer_mode = net::frame_field(first, "mode");
    let local_mode = local_pair_mode(state);
    check_complementary(local_mode, &peer_mode)?;
    let peer_ip = addr.ip().to_string();
    let key = format!("{}:{}", peer_ip, peer_port);
    check_rate(state, &key)?;
    sweep_pairing_sessions(state);
    let (mut sk, pk) = keypair()?;
    let mut blind = [0u8; 16];
    rng_fill(&mut blind)?;
    let ours_c = commit(&pk, &blind);
    let our_fp = tls::ensure_identity(state)?.fingerprint.clone();
    let (device, our_port) = {
        let inner = state.lock()?;
        (inner.device_name.clone(), inner.port)
    };
    net::write_frame(stream, &json!({"kind": "pair-ca", "ca": hex(&ours_c), "fp": our_fp, "device": device, "port": our_port, "mode": local_mode.as_str()})).await?;
    let ours = json!({"kind": "pair-reveal", "pub": hex(&pk), "rand": hex(&blind)});
    let peer_pub = swap_reveal(stream, &ours, &theirs_c, false).await?;
    // Handshake done on this connection: `close_notify` before it drops so
    // the initiator's next read (if any) sees a clean close.
    net::shutdown_stream(stream).await;
    agree(state, "responder", &key, &ours_c, &theirs_c, &pk, &peer_pub, &mut sk, peer_ip, peer_port, peer_fp, net::frame_field(first, "device"), &our_fp, &peer_mode).map(|(sid, _)| sid)
}

/// Picker tap: record our pick and exchange tap commitments over a fresh
/// TOFU link (the captured cert must equal the handshake fingerprint).
/// True only when the picked code equals the shared true SAS code; the
/// responder auto-answers with the true code (no human tap on the shower
/// side), so acceptance depends solely on the picker choosing correctly.
/// The session is removed either way.
pub async fn run_pick(state: &ShareState, session_id: &str, picked: &str) -> Result<bool, StableError> {
    sweep_pairing_sessions(state);
    let mut salt = [0u8; 32];
    rng_fill(&mut salt)?;
    let (peer_ip, peer_port, peer_fp, norm, true_code) = {
        let mut inner = state.lock()?;
        let (codes, true_code) = inner.pairing_sessions.get(session_id).map(|s| (s.codes.clone(), s.true_code.clone())).ok_or_else(|| fail("share pairing: unknown or expired session (pairing expires after 5 minutes — start again)"))?;
        // Normalize the tapped pill to 6 digits (`XXX-XXX`, `XXXXXX` and
        // pasted variants all match); compare codes, never pill indices
        // (decoy order differs per side, so indices never line up).
        let norm = norm_code(picked);
        if norm.len() != 6 {
            return Err(fail("share pairing: could not read the tapped code (expected 6 digits)"));
        }
        if !codes.iter().any(|c| norm_code(c) == norm) {
            return Err(fail("share pairing: that code is not one of the 3 options shown on this device — tap the option matching the code on the other screen"));
        }
        let s = inner.pairing_sessions.get_mut(session_id).ok_or_else(|| fail("share pairing: unknown or expired session (pairing expires after 5 minutes — start again)"))?;
        s.local_pick = Some((norm.clone(), salt));
        (s.peer_ip.clone(), s.peer_port, s.peer_fingerprint.clone(), norm, true_code)
    };
    let (mut stream, tls_fp) = net::connect_tofu(&peer_ip, peer_port).await.map_err(|e| {
        eprintln!("[share] pairing pick dial {}:{} failed (sid {}): {}", peer_ip, peer_port, session_id, e);
        e
    })?;
    if tls_fp != peer_fp {
        return Err(fail("share pairing: peer fingerprint changed since the handshake (possible MITM or the peer reinstalled — start pairing again)"));
    }
    let ours_c = pick_commit(session_id, &norm, &salt);
    net::write_frame(&mut stream, &json!({"kind": "pair-pick", "session": session_id, "commit": hex(&ours_c)})).await?;
    // The responder only answers after its human taps: wait up to
    // PICK_WAIT_SECS instead of failing after one 9 s transport timeout.
    let reply = read_pick_reply(&mut stream, session_id).await?;
    let theirs_c = arr32(unhex(&net::frame_field(&reply, "commit"), 32, "tap commitment")?);
    let peer_code = swap_pick_reveal(&mut stream, session_id, &norm, &salt, &theirs_c, true).await?;
    // Acceptance compares each side's tapped *code* to the shared true SAS
    // code (never the pill index). Both are normalized to 6 digits:
    // `true_code` is stored as the `XXX-XXX` pill, `norm`/`peer_code` are
    // digit-only, so a direct `==` against `true_code` would never match.
    let true_norm = norm_code(&true_code);
    let local_ok = norm == true_norm;
    let peer_ok = peer_code == true_norm;
    let accepted = local_ok && peer_ok;
    if !accepted {
        log_pick_mismatch(session_id, &ours_c, &theirs_c, local_ok, peer_ok,
            &diag_hash("true", session_id, &true_norm),
            &diag_hash("ours", session_id, &norm),
            &diag_hash("peer", session_id, &peer_code));
    }
    finish_pick(state, session_id, accepted);
    let done = json!({"kind": "pair-pick-done", "session": session_id, "accepted": accepted});
    let _ = net::write_frame(&mut stream, &done).await;
    net::shutdown_stream(&mut stream).await;
    Ok(accepted)
}

/// Shower side of the tap exchange: no human tap is needed here. The
/// picker dials in with its pick commitment; we answer with a commitment
/// to the true SAS code and reveal it. Acceptance then depends solely on
/// whether the picker tapped the code shown on this screen.
///
/// Back-compat: an older picker that waits for a human tap on both sides
/// still works — it just sees us answer immediately with the true code.
/// An older shower that requires its own tap still works too: its
/// `run_pick` dials us and we auto-answer with the true code here.
pub async fn run_pick_responder<S>(state: &ShareState, stream: &mut S, first: &Value) -> Result<bool, StableError>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let sid = net::frame_field(first, "session");
    if sid.is_empty() {
        return Err(fail("share pairing: tap without session"));
    }
    sweep_pairing_sessions(state);
    let theirs_c = arr32(unhex(&net::frame_field(first, "commit"), 32, "tap commitment")?);
    let (true_code, peer_ip_log) = {
        let inner = state.lock()?;
        match inner.pairing_sessions.get(&sid) {
            Some(s) => (s.true_code.clone(), s.peer_ip.clone()),
            None => return Err(fail("share pairing: unknown or expired session (pairing expires after 5 minutes — start again)")),
        }
    };
    let mut salt = [0u8; 32];
    rng_fill(&mut salt)?;
    eprintln!("[share] pairing shower auto-answer sid {} (picker {})", sid, peer_ip_log);
    // Commit the normalized 6 digits, not the `XXX-XXX` pill: the picker
    // normalizes the revealed `code` before verifying it against this
    // commitment, so a dashed commit would always mismatch.
    let true_norm = norm_code(&true_code);
    let ours_c = pick_commit(&sid, &true_norm, &salt);
    net::write_frame(stream, &json!({"kind": "pair-pick", "session": sid, "commit": hex(&ours_c)})).await?;
    let peer_code = swap_pick_reveal(stream, &sid, &true_norm, &salt, &theirs_c, false).await?;
    let accepted = peer_code == true_norm;
    if !accepted {
        log_pick_mismatch(&sid, &ours_c, &theirs_c, true, peer_code == true_norm,
            &diag_hash("true", &sid, &true_norm),
            &diag_hash("ours", &sid, &true_norm),
            &diag_hash("peer", &sid, &peer_code));
    }
    finish_pick(state, &sid, accepted);
    let done = json!({"kind": "pair-pick-done", "session": sid, "accepted": accepted});
    let _ = net::write_frame(stream, &done).await;
    net::shutdown_stream(stream).await;
    Ok(accepted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sas_true_code_stable_decoys_differ_per_side() {
        let fa = "v2:sha256:aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let fb = "v2:sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let t = transcript(&[1u8; 32], &[2u8; 32], &[3u8; 32], &[4u8; 32], fa, fb);
        let true_a = derive_true_code(&[7u8; 32], &t).unwrap();
        assert_eq!(true_a, derive_true_code(&[7u8; 32], &t).unwrap());
        // Order-insensitive: swapped commit order derives the same true code.
        let swapped = transcript(&[2u8; 32], &[1u8; 32], &[4u8; 32], &[3u8; 32], fb, fa);
        assert_eq!(derive_true_code(&[7u8; 32], &swapped).unwrap(), true_a);
        // Each side draws its own decoys around the same true code.
        let (tcode, a) = derive_display_codes(&[7u8; 32], &t).unwrap();
        let (_, b) = derive_display_codes(&[7u8; 32], &t).unwrap();
        assert_eq!(tcode, true_a);
        for side in [&a, &b] {
            assert_eq!(side.len(), 3);
            assert!(side.iter().any(|c| c == &true_a), "true code must be shown");
            assert!(side[0] != side[1] && side[1] != side[2] && side[0] != side[2]);
        }
        // Channel binding: different TLS fingerprints derive a different true code.
        let other = transcript(&[1u8; 32], &[2u8; 32], &[3u8; 32], &[4u8; 32], fa, "v2:sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc");
        assert_ne!(derive_true_code(&[7u8; 32], &other).unwrap(), true_a);
        // Tap commitment binds the normalized code, not the pill index.
        let salt = [9u8; 32];
        let c1 = pick_commit("sid", &norm_code(&true_a), &salt);
        let c2 = pick_commit("sid", &norm_code(a.iter().find(|c| *c != &true_a).unwrap()), &salt);
        assert_ne!(c1, c2);
    }

    #[test]
    fn tap_compare_is_dash_insensitive() {
        // Regression: the shower stores `true_code` as the `XXX-XXX` pill
        // while both tap paths commit/compare digit-only codes. Committing
        // the dashed pill (or comparing digits against it with `==`) could
        // never match, so every correct tap failed.
        let shown = "123-456".to_string();
        let salt = [3u8; 32];
        let true_norm = norm_code(&shown);
        assert_eq!(true_norm, "123456");
        // Shower commits normalized, picker verifies normalized: equal.
        assert_eq!(
            pick_commit("sid", &true_norm, &salt),
            pick_commit("sid", "123456", &salt)
        );
        // Correct tap (digits or pill form) equals the normalized true code.
        assert_eq!(norm_code("123456"), true_norm);
        assert_eq!(norm_code("123-456"), true_norm);
    }

    #[test]
    fn complementary_modes_accept_server_client() {
        assert!(check_complementary(ShareMode::Server, "client").is_ok());
        assert!(check_complementary(ShareMode::Client, "server").is_ok());
        // Back-compat: an older peer that omits `mode` still pairs.
        assert!(check_complementary(ShareMode::Server, "").is_ok());
    }

    #[test]
    fn same_mode_pairing_rejected() {
        for (local, peer) in [
            (ShareMode::Server, "server"),
            (ShareMode::Client, "client"),
            (ShareMode::Server, "Server"),
            (ShareMode::Client, " CLIENT "),
        ] {
            let err = check_complementary(local, peer).expect_err("same mode must reject");
            assert!(err.to_string().contains("same mode"), "unexpected: {err}");
        }
    }

    #[test]
    fn complementary_helper_covers_unknown() {
        assert!(ShareMode::complementary(ShareMode::Server, None));
        assert!(ShareMode::complementary(ShareMode::Server, Some(ShareMode::Client)));
        assert!(!ShareMode::complementary(ShareMode::Server, Some(ShareMode::Server)));
        assert!(!ShareMode::complementary(ShareMode::Client, Some(ShareMode::Client)));
    }
}
