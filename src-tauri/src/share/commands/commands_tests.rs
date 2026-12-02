use crate::share::state::{ShareMode, TrustedPeer};

use super::audio::resolve_audio_target;
use super::{build_status, find_peer_target_locked, ShareState};

#[test]
fn resolve_audio_target_no_deadlock_and_falls_back_to_first_trusted() {
    let state = ShareState::default();
    {
        let mut inner = state.lock().unwrap();
        inner.mode = ShareMode::Client;
        inner.trusted_peers.push(TrustedPeer {
            id: "peer-1".into(),
            fingerprint: "fp-1".into(),
            hostname: "host-1".into(),
            ip: "192.168.1.50".into(),
            first_seen: 1,
            port: 24800,
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            role_at_pair: "controlled".into(),
            peer_mode: "server".into(),
            addresses: vec!["192.168.1.50".into()],
        });
    }
    // No active_peer and None arg -> must resolve first trusted peer without deadlocking.
    let (ip, port, fp) = resolve_audio_target(&state, None).expect("resolved first trusted peer");
    assert_eq!(ip, "192.168.1.50");
    assert_eq!(port, 24800);
    assert_eq!(fp, "fp-1");

    // Explicit arg works while lock held via find_peer_target_locked.
    let inner = state.lock().unwrap();
    let (ip2, port2, fp2) = find_peer_target_locked(&inner, "peer-1").unwrap();
    assert_eq!((ip2.as_str(), port2, fp2.as_str()), ("192.168.1.50", 24800, "fp-1"));
}

#[test]
fn build_status_reads_cleanly_without_deadlock() {
    let state = ShareState::default();
    let dto = build_status(&state).expect("status builds cleanly");
    assert!(!dto.enabled);
    assert_eq!(dto.mode, "off");
    assert_eq!(dto.port, 24800);
    assert!(!dto.uipi_blocked);
}
