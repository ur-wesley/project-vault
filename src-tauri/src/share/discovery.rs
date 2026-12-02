//! mDNS discovery for Vault Share: advertise this device on
//! `_pvshare._tcp.local.` and browse for LAN peers.
//!
//! mdns-sd is synchronous (flume channel), so browsing runs in
//! `spawn_blocking`. The advertiser daemon lives in a process-global slot so
//! the registration survives after `start_advertise` returns. Nothing runs
//! while share is disabled.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};

use crate::error::{codes, StableError};
use crate::share::net;
use crate::share::state::{PeerInfo, ShareMode, ShareState};
use crate::share::tls;

/// mDNS service type for Vault Share (FQDN form with trailing dot).
pub const SERVICE_TYPE: &str = "_pvshare._tcp.local.";
/// Suffix stripped from a fullname to recover the instance name.
const SERVICE_SUFFIX: &str = "._pvshare._tcp.local.";
/// TXT key carrying the `v2:sha256:<hex>` TLS fingerprint.
pub const TXT_FINGERPRINT: &str = "fp";
/// TXT key carrying the human device name.
pub const TXT_DEVICE: &str = "device";
/// TXT key carrying the live share mode (`server`/`client`). Peers that
/// omit it are older builds: their mode stays unknown (never a conflict).
pub const TXT_MODE: &str = "mode";
/// Default browse window when the caller passes none.
pub const DEFAULT_BROWSE_SECS: u64 = 5;
/// Hard cap for one browse window.
pub const MAX_BROWSE_SECS: u64 = 30;

/// A LAN device found via mDNS browse (includes the service port).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscoveredPeer {
    pub id: String,
    pub hostname: String,
    pub ip: String,
    pub port: u16,
    pub fingerprint: String,
    /// Live share mode the peer advertised (`server`/`client`/`""` unknown).
    #[serde(default)]
    pub mode: String,
    pub last_seen: i64,
    /// All advertised IPv4 candidates, host-first ranked (see
    /// [`rank_ipv4`]). `ip` is `addresses[0]` (the dial default); the
    /// frontend picker offers the rest without re-browsing.
    #[serde(default)]
    pub addresses: Vec<String>,
}

/// Rank an IPv4 address for dial preference (lower wins):
/// 0: Physical private LAN (`192.168/16`, `10/8`)
/// 1: `172.16/12` (frequently Docker/WSL/Hyper-V virtual adapters on Windows)
/// 2: Tailscale CGNAT (`100.64/10`)
/// 3: Public IPv4
/// 4: Link-local (`169.254/16`)
/// 5: Loopback (`127/8`)
pub fn rank_ipv4(octets: &[u8; 4]) -> u8 {
    if octets[0] == 127 {
        return 5;
    }
    if octets[0] == 169 && octets[1] == 254 {
        return 4;
    }
    if octets[0] == 10 || (octets[0] == 192 && octets[1] == 168) {
        return 0;
    }
    if octets[0] == 172 && (16..=31).contains(&octets[1]) {
        return 1;
    }
    if octets[0] == 100 && (64..=127).contains(&octets[1]) {
        return 2;
    }
    3
}

/// Rank any IP string for dial preference. IPv6 / unparseable sort as
/// public (3); loopback names sort worst (5).
pub fn rank_ip_str(raw: &str) -> u8 {
    use std::net::IpAddr;
    use std::str::FromStr;
    let trimmed = raw.trim();
    if let Ok(IpAddr::V4(v4)) = IpAddr::from_str(trimmed) {
        rank_ipv4(&v4.octets())
    } else if let Ok(IpAddr::V6(v6)) = IpAddr::from_str(trimmed) {
        if v6.is_loopback() {
            5
        } else {
            3
        }
    } else {
        3
    }
}

/// Sort IPv4 candidates host-first (rank, then numeric address for
/// stability). Does not filter.
pub fn sort_addrs_v4(addrs: &[std::net::Ipv4Addr]) -> Vec<std::net::Ipv4Addr> {
    let mut sorted = addrs.to_vec();
    sorted.sort_by_key(|a| (rank_ipv4(&a.octets()), *a));
    sorted
}

/// Best dial address: host-first pick, loopback only when it is the sole
/// option (a host that only advertises `127.x` is still dialable locally).
pub fn pick_best_v4(addrs: &[std::net::Ipv4Addr]) -> Option<std::net::Ipv4Addr> {
    if addrs.is_empty() {
        return None;
    }
    let non_loop: Vec<std::net::Ipv4Addr> = addrs.iter().copied().filter(|a| a.octets()[0] != 127).collect();
    let pool = if non_loop.is_empty() { addrs } else { non_loop.as_slice() };
    sort_addrs_v4(pool).into_iter().next()
}

impl From<DiscoveredPeer> for PeerInfo {
    fn from(peer: DiscoveredPeer) -> Self {
        let addresses = if peer.addresses.is_empty() {
            vec![peer.ip.clone()]
        } else {
            peer.addresses.clone()
        };
        PeerInfo {
            id: peer.id.clone(),
            hostname: peer.hostname.clone(),
            ip: peer.ip.clone(),
            fingerprint: peer.fingerprint.clone(),
            role: "lan".to_string(),
            peer_mode: peer.mode.clone(),
            last_seen: peer.last_seen,
            discovered_at: peer.last_seen,
            port: peer.port,
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            addresses,
        }
    }
}

struct AdvertiserSlot {
    daemon: Option<ServiceDaemon>,
    key: Option<String>,
    fullname: Option<String>,
}

static ADVERTISER: OnceLock<Mutex<AdvertiserSlot>> = OnceLock::new();

fn slot() -> &'static Mutex<AdvertiserSlot> {
    ADVERTISER.get_or_init(|| {
        Mutex::new(AdvertiserSlot {
            daemon: None,
            key: None,
            fullname: None,
        })
    })
}

fn poisoned() -> StableError {
    StableError::new(codes::INTERNAL, "share advertise lock poisoned")
}

/// Reconcile the advertiser with current state: advertise when enabled and
/// the mode is not Off (both Server and Client want to be discoverable),
/// otherwise stop. Never fails the caller on mDNS errors.
pub fn sync_advertise(state: &ShareState) {
    let (enabled, mode) = match state.lock() {
        Ok(inner) => (inner.enabled, inner.mode),
        Err(_) => return,
    };
    if enabled && mode != ShareMode::Off {
        if let Err(e) = start_advertise(state) {
            eprintln!("[share] advertise failed: {}", e);
        }
    } else {
        stop_advertise();
    }
}

/// Register (or re-register on name/port/fingerprint change) the mDNS
/// service. No-op when already advertising the same record; stops when
/// share is disabled.
pub fn start_advertise(state: &ShareState) -> Result<(), StableError> {
    let (enabled, port, device_name, mode) = {
        let inner = state.lock()?;
        (
            inner.enabled,
            inner.port,
            inner.device_name.clone(),
            ShareMode::normalize_peer_mode(inner.mode.as_str()),
        )
    };
    if !enabled {
        stop_advertise();
        return Ok(());
    }
    let fingerprint = tls::ensure_identity(state)?.fingerprint.clone();
    let instance = sanitize_instance(&device_name);
    let host = sanitize_host(&device_name);
    let key = format!("{instance}|{port}|{fingerprint}|{mode}");
    {
        let current = slot().lock().map_err(|_| poisoned())?;
        if current.daemon.is_some() && current.key.as_deref() == Some(key.as_str()) {
            return Ok(());
        }
    }
    stop_advertise();
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    let properties = [
        (TXT_FINGERPRINT, fingerprint.as_str()),
        (TXT_DEVICE, device_name.as_str()),
        (TXT_MODE, mode.as_str()),
    ];
    let info = ServiceInfo::new(SERVICE_TYPE, &instance, &host, "", port, &properties[..])
        .map_err(|e| fail(format!("share advertise: {}", e)))?
        .enable_addr_auto();
    let fullname = info.get_fullname().to_string();
    let daemon = ServiceDaemon::new().map_err(|e| fail(format!("share mdns daemon: {}", e)))?;
    daemon
        .register(info)
        .map_err(|e| fail(format!("share advertise register: {}", e)))?;
    let mut current = slot().lock().map_err(|_| poisoned())?;
    current.daemon = Some(daemon);
    current.key = Some(key);
    current.fullname = Some(fullname);
    Ok(())
}

/// Unregister the mDNS service and shut the advertiser daemon down.
pub fn stop_advertise() {
    let daemon = slot().lock().ok().and_then(|mut current| {
        current.key = None;
        current.fullname = None;
        current.daemon.take()
    });
    if let Some(daemon) = daemon {
        let _ = daemon.shutdown();
    }
}

/// Browse for LAN peers for up to `timeout_secs` (1-30, default 5).
/// Returns an empty list while share is disabled. Client-only: a server
/// rejects with a reason (it advertises + listens only; pairing stays
/// dial-either-way and is exempt). Found peers are merged
/// into [`ShareState`] with role `lan`.
pub async fn browse_peers(
    state: &ShareState,
    timeout_secs: Option<u64>,
) -> Result<Vec<DiscoveredPeer>, StableError> {
    let (enabled, mode) = state
        .lock()
        .map(|inner| (inner.enabled, inner.mode))
        .unwrap_or((false, ShareMode::Off));
    if !enabled {
        return Ok(Vec::new());
    }
    if let Some(reason) = ShareMode::client_dial_block_reason(mode) {
        return Err(StableError::new(
            codes::INTERNAL,
            format!("share discover: {}", reason),
        ));
    }
    let window = timeout_secs
        .unwrap_or(DEFAULT_BROWSE_SECS)
        .clamp(1, MAX_BROWSE_SECS);
    let own_fingerprint = tls::ensure_identity(state)
        .map(|identity| identity.fingerprint.clone())
        .unwrap_or_default();
    let found = tokio::task::spawn_blocking(move || browse_blocking(window, &own_fingerprint))
        .await
        .map_err(|e| StableError::new(codes::INTERNAL, format!("share browse task: {}", e)))??;
    remember_peers(state, &found)?;
    Ok(found)
}

fn browse_blocking(
    window_secs: u64,
    own_fingerprint: &str,
) -> Result<Vec<DiscoveredPeer>, StableError> {
    let fail = |what: String| StableError::new(codes::INTERNAL, what);
    let daemon = ServiceDaemon::new().map_err(|e| fail(format!("share browse daemon: {}", e)))?;
    let receiver = daemon
        .browse(SERVICE_TYPE)
        .map_err(|e| fail(format!("share browse: {}", e)))?;
    let deadline = Instant::now() + Duration::from_secs(window_secs);
    let mut resolved: HashMap<String, ResolvedService> = HashMap::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match receiver.recv_timeout(remaining) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                resolved.insert(info.get_fullname().to_string(), *info);
            }
            Ok(ServiceEvent::ServiceRemoved(_ty, fullname)) => {
                resolved.remove(&fullname);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = daemon.stop_browse(SERVICE_TYPE);
    let _ = daemon.shutdown();
    let now = net::now_ms();
    let mut peers: Vec<DiscoveredPeer> = resolved
        .values()
        .filter_map(|info| to_peer(info, now))
        .filter(|peer| peer.fingerprint.is_empty() || peer.fingerprint != own_fingerprint)
        .collect();
    peers.sort_by(|a, b| a.hostname.cmp(&b.hostname).then_with(|| a.ip.cmp(&b.ip)));
    Ok(peers)
}

fn to_peer(info: &ResolvedService, now: i64) -> Option<DiscoveredPeer> {
    let fullname = info.get_fullname();
    let instance = fullname.strip_suffix(SERVICE_SUFFIX).unwrap_or(fullname);
    let fingerprint = info
        .get_property_val_str(TXT_FINGERPRINT)
        .unwrap_or("")
        .to_string();
    let hostname = info
        .get_property_val_str(TXT_DEVICE)
        .filter(|name| !name.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| instance.to_string());
    let v4: Vec<std::net::Ipv4Addr> = info.get_addresses_v4().iter().copied().collect();
    let ip = pick_best_v4(&v4)
        .map(|addr| addr.to_string())
        .or_else(|| {
            info.get_addresses()
                .iter()
                .next()
                .map(|addr| addr.to_string())
        })?;
    // All v4 candidates host-first for the frontend `ip:port` picker.
    // Loopback stays listed (hidden frontend-side unless sole) so a
    // loopback-only host still dials; the dial default `ip` is
    // `addresses[0]`.
    let addresses: Vec<String> = if v4.is_empty() {
        vec![ip.clone()]
    } else {
        sort_addrs_v4(&v4).iter().map(|addr| addr.to_string()).collect()
    };
    let id = if fingerprint.is_empty() {
        format!("{ip}:{}", info.get_port())
    } else {
        fingerprint.clone()
    };
    // Older builds omit the mode TXT: normalize to "" (unknown, never a
    // same-mode conflict) instead of keeping the raw string.
    let mode = ShareMode::normalize_peer_mode(info.get_property_val_str(TXT_MODE).unwrap_or(""));
    Some(DiscoveredPeer {
        id,
        hostname,
        ip,
        port: info.get_port(),
        fingerprint,
        mode,
        last_seen: now,
        addresses,
    })
}

fn remember_peers(state: &ShareState, found: &[DiscoveredPeer]) -> Result<(), StableError> {
    if found.is_empty() {
        return Ok(());
    }
    let mut inner = state.lock()?;
    for peer in found {
        // Candidate list for the frontend `ip:port` picker (host-first).
        // Older tests build `DiscoveredPeer` without it: fall back to the
        // single dial IP so `addresses` is never empty.
        let candidates: Vec<String> = if peer.addresses.is_empty() {
            vec![peer.ip.clone()]
        } else {
            peer.addresses.clone()
        };
        if let Some(existing) = inner.peers.iter_mut().find(|p| {
            p.id == peer.id
                || (!peer.fingerprint.is_empty() && p.fingerprint == peer.fingerprint)
        }) {
            existing.last_seen = peer.last_seen;
            existing.addresses = candidates.clone();
            // A user-picked dial IP survives re-browse while it is still
            // advertised; otherwise fall back to the host-first best.
            // Working dial targets are never yanked by rank alone (the
            // initial pick is already host-first, and the picker exists
            // for manual switches). The live port always wins (below).
            if !candidates.contains(&existing.ip) {
                existing.ip = peer.ip.clone();
            }
            existing.hostname = peer.hostname.clone();
            // The peer's port is automatic and changes on restart: always
            // take the freshly advertised one, never keep a stale dial port.
            existing.port = peer.port;
            if !peer.fingerprint.is_empty() {
                existing.fingerprint = peer.fingerprint.clone();
            }
            // Live mode refreshes on every browse; an omitted mode (older
            // peer) keeps the stored value instead of clobbering it.
            if !peer.mode.is_empty() {
                existing.peer_mode = peer.mode.clone();
            }
            existing.role = "lan".to_string();
        } else {
            inner.peers.push(PeerInfo::from(peer.clone()));
        }
    }
    // Stale eviction never drops the connected peer or a paired device: an
    // mDNS miss must not remove the entry `share_get_status` serves as the
    // source of truth for the Connected-now card.
    let now = net::now_ms();
    let active = inner.active_peer.clone();
    let pinned: Vec<(String, String)> = inner
        .trusted_peers
        .iter()
        .map(|t| (t.id.clone(), t.fingerprint.clone()))
        .collect();
    inner.peers.retain(|p| {
        if now.saturating_sub(p.last_seen) < net::PEER_STALE_MS {
            return true;
        }
        if let Some(a) = active.as_deref() {
            if p.id == a || (!p.fingerprint.is_empty() && p.fingerprint == a) {
                return true;
            }
        }
        pinned.iter().any(|(id, fp)| {
            p.id == *id || (!p.fingerprint.is_empty() && (&p.fingerprint == fp || &p.fingerprint == id))
        })
    });
    Ok(())
}

fn sanitize_instance(device_name: &str) -> String {
    let trimmed = device_name.trim();
    if trimmed.is_empty() {
        "vault-device".to_string()
    } else {
        trimmed.to_string()
    }
}

fn sanitize_host(device_name: &str) -> String {
    let mut host: String = device_name
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    host = host.trim_matches('-').to_string();
    if host.is_empty() {
        host = "vault-device".to_string();
    }
    host.push_str(".local.");
    host
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::share::state::PeerInfo;

    fn discovered(id: &str, fingerprint: &str, last_seen: i64) -> DiscoveredPeer {
        DiscoveredPeer {
            id: id.to_string(),
            hostname: "client-pc".to_string(),
            ip: "192.168.1.20".to_string(),
            port: 51234,
            fingerprint: fingerprint.to_string(),
            mode: "client".to_string(),
            last_seen,
            addresses: vec!["192.168.1.20".to_string()],
        }
    }

    fn known_peer(id: &str, fingerprint: &str, last_seen: i64) -> PeerInfo {
        PeerInfo {
            id: id.to_string(),
            hostname: "client-pc".to_string(),
            ip: "192.168.1.20".to_string(),
            fingerprint: fingerprint.to_string(),
            role: "lan".to_string(),
            peer_mode: String::new(),
            last_seen,
            discovered_at: last_seen,
            port: 51234,
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            addresses: vec!["192.168.1.20".to_string()],
        }
    }

    fn v4(s: &str) -> std::net::Ipv4Addr {
        s.parse().expect("test ipv4")
    }

    #[test]
    fn rank_orders_host_lan_first_loopback_last() {
        assert_eq!(rank_ipv4(&v4("192.168.1.20").octets()), 0);
        assert_eq!(rank_ipv4(&v4("10.0.0.5").octets()), 0);
        // 172.16-31/12 often belongs to WSL/Docker/Hyper-V virtual NICs -> below 192.168/10.
        assert_eq!(rank_ipv4(&v4("172.16.4.2").octets()), 1);
        assert_eq!(rank_ipv4(&v4("172.31.255.1").octets()), 1);
        // 172.32.x is public, not private.
        assert_eq!(rank_ipv4(&v4("172.32.0.1").octets()), 3);
        assert_eq!(rank_ipv4(&v4("100.64.0.7").octets()), 2);
        assert_eq!(rank_ipv4(&v4("100.127.9.9").octets()), 2);
        assert_eq!(rank_ipv4(&v4("8.8.8.8").octets()), 3);
        assert_eq!(rank_ipv4(&v4("169.254.10.20").octets()), 4);
        assert_eq!(rank_ipv4(&v4("127.0.0.1").octets()), 5);
    }

    #[test]
    fn physical_lan_beats_virtual_172_adapter() {
        let addrs = vec![v4("172.24.16.1"), v4("192.168.1.20")];
        assert_eq!(pick_best_v4(&addrs), Some(v4("192.168.1.20")));
    }

    #[test]
    fn best_pick_prefers_lan_over_tailscale_public_linklocal_loopback() {
        let addrs = vec![
            v4("127.0.0.1"),
            v4("169.254.10.20"),
            v4("8.8.8.8"),
            v4("100.64.0.7"),
            v4("192.168.1.20"),
        ];
        assert_eq!(pick_best_v4(&addrs), Some(v4("192.168.1.20")));
        // Without LAN, Tailscale beats public.
        let tail = vec![v4("8.8.8.8"), v4("100.64.0.7"), v4("169.254.10.20")];
        assert_eq!(pick_best_v4(&tail), Some(v4("100.64.0.7")));
        // Link-local beats loopback.
        let stale = vec![v4("127.0.0.1"), v4("169.254.10.20")];
        assert_eq!(pick_best_v4(&stale), Some(v4("169.254.10.20")));
        // Loopback only when sole.
        assert_eq!(pick_best_v4(&[v4("127.0.0.1")]), Some(v4("127.0.0.1")));
        assert_eq!(pick_best_v4(&[]), None);
    }

    #[test]
    fn remember_keeps_chosen_dial_ip_and_takes_live_port() {
        let state = ShareState::default();
        let now = net::now_ms();
        // Stored peer dials a user-picked Tailscale IP on a stale port.
        let mut stored = known_peer("fp-aaa", "fp-aaa", now);
        stored.ip = "100.64.0.7".to_string();
        stored.port = 11111;
        stored.addresses = vec!["192.168.1.20".to_string(), "100.64.0.7".to_string()];
        state.lock().expect("lock").peers.push(stored);
        let mut fresh = discovered("fp-aaa", "fp-aaa", now);
        fresh.port = 51234;
        fresh.addresses = vec!["192.168.1.20".to_string(), "100.64.0.7".to_string()];
        remember_peers(&state, &[fresh]).expect("remember");
        let inner = state.lock().expect("lock");
        assert_eq!(inner.peers[0].ip, "100.64.0.7", "chosen dial IP survives re-browse");
        assert_eq!(inner.peers[0].port, 51234, "live port wins over stale");
    }

    #[test]
    fn remember_falls_back_to_best_when_chosen_ip_vanishes() {
        let state = ShareState::default();
        let now = net::now_ms();
        let mut stored = known_peer("fp-aaa", "fp-aaa", now);
        stored.ip = "100.64.0.7".to_string();
        stored.addresses = vec!["100.64.0.7".to_string()];
        state.lock().expect("lock").peers.push(stored);
        // Fresh advert no longer lists the Tailscale IP: fall back to LAN.
        remember_peers(&state, &[discovered("fp-aaa", "fp-aaa", now)]).expect("remember");
        let inner = state.lock().expect("lock");
        assert_eq!(inner.peers[0].ip, "192.168.1.20");
        assert_eq!(inner.peers[0].addresses, vec!["192.168.1.20".to_string()]);
    }

    #[test]
    fn merges_by_fingerprint_without_duplicating() {
        let state = ShareState::default();
        let now = net::now_ms();
        state
            .lock()
            .expect("lock")
            .peers
            .push(known_peer("stale-id", "fp-aaa", now));
        remember_peers(&state, &[discovered("fp-aaa", "fp-aaa", now)])
            .expect("remember");
        let inner = state.lock().expect("lock");
        assert_eq!(inner.peers.len(), 1, "same fingerprint must not duplicate");
        assert_eq!(inner.peers[0].id, "stale-id");
        assert_eq!(inner.peers[0].fingerprint, "fp-aaa");
    }

    #[test]
    fn retains_connected_and_paired_peers_when_stale() {
        let state = ShareState::default();
        let now = net::now_ms();
        let stale = now - net::PEER_STALE_MS - 1_000;
        {
            let mut inner = state.lock().expect("lock");
            inner.active_peer = Some("fp-active".to_string());
            inner.peers.push(known_peer("fp-active", "fp-active", stale));
            inner.peers.push(known_peer("fp-paired", "fp-paired", stale));
            inner.peers.push(known_peer("gone", "", stale));
            inner.trusted_peers.push(crate::share::state::TrustedPeer {
                id: "fp-paired".to_string(),
                fingerprint: "fp-paired".to_string(),
                hostname: "paired-pc".to_string(),
                ip: "192.168.1.21".to_string(),
                first_seen: stale,
                port: 24800,
                mouse_enabled: true,
                keyboard_enabled: true,
                clipboard_enabled: true,
                audio_enabled: true,
                layout_position: None,
                addresses: vec!["192.168.1.21".to_string()],
                role_at_pair: String::new(),
                peer_mode: String::new(),
            });
        }
        remember_peers(&state, &[discovered("fresh", "fp-fresh", now)]).expect("remember");
        let inner = state.lock().expect("lock");
        let ids: Vec<&str> = inner.peers.iter().map(|p| p.id.as_str()).collect();
        assert!(ids.contains(&"fp-active"), "connected peer kept: {ids:?}");
        assert!(ids.contains(&"fp-paired"), "paired peer kept: {ids:?}");
        assert!(ids.contains(&"fresh"), "fresh browse result kept: {ids:?}");
        assert!(!ids.contains(&"gone"), "stale unknown peer evicted: {ids:?}");
    }

    #[test]
    fn browse_refreshes_live_mode_without_clobbering() {
        let state = ShareState::default();
        let now = net::now_ms();
        // Fresh adverts carry the peer's live mode into PeerInfo.
        remember_peers(&state, &[discovered("fp-aaa", "fp-aaa", now)]).expect("remember");
        assert_eq!(state.lock().expect("lock").peers[0].peer_mode, "client");
        // An advert without a mode (older build) keeps the stored value.
        let mut without_mode = discovered("fp-aaa", "fp-aaa", now);
        without_mode.mode = String::new();
        remember_peers(&state, &[without_mode]).expect("remember");
        assert_eq!(state.lock().expect("lock").peers[0].peer_mode, "client");
        // A mode flip (server -> client) is taken immediately.
        let mut flipped = discovered("fp-aaa", "fp-aaa", now);
        flipped.mode = "server".to_string();
        remember_peers(&state, &[flipped]).expect("remember");
        assert_eq!(state.lock().expect("lock").peers[0].peer_mode, "server");
    }
}
