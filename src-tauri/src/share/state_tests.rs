use super::*;

#[test]
fn normalize_peer_mode_keeps_server_client_only() {
    assert_eq!(ShareMode::normalize_peer_mode("server"), "server");
    assert_eq!(ShareMode::normalize_peer_mode(" Client "), "client");
    assert_eq!(ShareMode::normalize_peer_mode(""), "");
    assert_eq!(ShareMode::normalize_peer_mode("off"), "");
    for classifier in ["lan", "manual", "untrusted", "peer", "controller", "controlled"] {
        assert_eq!(
            ShareMode::normalize_peer_mode(classifier),
            "",
            "{classifier} must not parse as a mode"
        );
    }
}

#[test]
fn client_dial_lock_rejects_server_only_pairing_exempt() {
    assert!(ShareMode::client_dial_block_reason(ShareMode::Server).is_some());
    assert_eq!(ShareMode::client_dial_block_reason(ShareMode::Client), None);
    assert_eq!(ShareMode::client_dial_block_reason(ShareMode::Off), None);
    let reason = ShareMode::client_dial_block_reason(ShareMode::Server).expect("server rejects");
    assert!(reason.contains("pairing"), "reject reason names the pairing exemption: {reason}");
}

fn peer_with_mode(mode: &str) -> PeerInfo {
    PeerInfo {
        id: "fp-aaa".to_string(),
        hostname: "client-pc".to_string(),
        ip: "192.168.1.20".to_string(),
        fingerprint: "fp-aaa".to_string(),
        role: "lan".to_string(),
        peer_mode: mode.to_string(),
        last_seen: 0,
        discovered_at: 0,
        port: DEFAULT_SHARE_PORT,
        mouse_enabled: true,
        keyboard_enabled: true,
        clipboard_enabled: true,
        audio_enabled: true,
        layout_position: None,
        addresses: vec!["192.168.1.20".to_string()],
    }
}

#[test]
fn peer_mode_serializes_as_peer_mode_and_reads_aliases() {
    let value = serde_json::to_value(peer_with_mode("client")).expect("serialize");
    assert_eq!(value.get("peerMode").and_then(|v| v.as_str()), Some("client"));
    assert_eq!(value.get("role").and_then(|v| v.as_str()), Some("lan"));
    for raw in [
        serde_json::json!({"peerMode": "server"}),
        serde_json::json!({"peer_mode": "server"}),
        serde_json::json!({"mode": "server"}),
    ] {
        let mut full = serde_json::to_value(peer_with_mode("")).expect("serialize");
        let obj = full.as_object_mut().expect("object");
        obj.remove("peerMode");
        for (k, v) in raw.as_object().expect("object") {
            obj.insert(k.clone(), v.clone());
        }
        let back: PeerInfo = serde_json::from_value(full).expect("deserialize");
        assert_eq!(back.peer_mode, "server");
    }
    let legacy: PeerInfo = serde_json::from_value(serde_json::to_value(peer_with_mode("")).expect("serialize"))
        .expect("deserialize");
    assert_eq!(legacy.peer_mode, "");
}

#[test]
fn server_phase_moves_only_on_ack_or_leave() {
    assert_eq!(
        server_phase_for(Some("peer"), false, false),
        ServerOwnership::Entering { peer: "peer".to_string() }
    );
    assert_eq!(
        server_phase_for(Some("peer"), true, false),
        ServerOwnership::Away { peer: "peer".to_string() }
    );
    assert_eq!(
        server_phase_for(Some("peer"), true, true),
        ServerOwnership::Leaving { peer: "peer".to_string() }
    );
    assert_eq!(server_phase_for(None, false, false), ServerOwnership::Local);
    assert!(server_phase_for(None, false, true).holder().is_none()
        || matches!(server_phase_for(None, false, true), ServerOwnership::Leaving { .. }));
}

#[test]
fn client_phase_moves_only_on_enter_or_leave() {
    assert_eq!(client_phase_for(None, false, false), ClientOwnership::Live);
    assert_eq!(
        client_phase_for(Some("srv"), true, false),
        ClientOwnership::Entering { controller: "srv".to_string() }
    );
    assert_eq!(
        client_phase_for(Some("srv"), false, false),
        ClientOwnership::Controlled { controller: "srv".to_string() }
    );
    assert_eq!(
        client_phase_for(Some("srv"), false, true),
        ClientOwnership::Leaving { controller: "srv".to_string() }
    );
}

#[test]
fn second_enter_is_ignored_leave_old_first_ordered() {
    assert!(!accept_inbound_enter(Some("a"), "b"));
    assert!(accept_inbound_enter(Some("a"), "a"));
    assert!(accept_inbound_enter(None, "b"));
    assert!(!accept_inbound_enter(Some("a"), ""));
    assert_eq!(leave_old_first(Some("a"), "b"), Some("a".to_string()));
    assert_eq!(leave_old_first(Some("a"), "a"), None);
    assert_eq!(leave_old_first(None, "b"), None);
    assert_eq!(leave_old_first(Some("a"), ""), None);
    let evs = leave_old_first_events(Some("a"), "b");
    assert_eq!(evs.len(), 2);
    assert!(matches!(&evs[0], crate::share::input::InputEvent::Leave { peer } if peer == "a"));
    assert!(matches!(&evs[1], crate::share::input::InputEvent::Enter { peer, .. } if peer == "b"));
    let same = leave_old_first_events(Some("a"), "a");
    assert_eq!(same.len(), 1);
}

#[test]
fn single_holder_never_dual_suppresses() {
    assert!(single_holder_ok(None, None));
    assert!(single_holder_ok(Some("a"), None));
    assert!(single_holder_ok(None, Some("a")));
    assert!(single_holder_ok(Some("a"), Some("a")));
    assert!(!single_holder_ok(Some("a"), Some("b")));
}

#[test]
fn cooldown_and_antiflap_gate_automatic_enter() {
    assert!(cooldown_blocks(&Some(("p".to_string(), 2000)), "p", 1999));
    assert!(!cooldown_blocks(&Some(("p".to_string(), 2000)), "p", 2000));
    assert!(!cooldown_blocks(&Some(("other".to_string(), 9999)), "p", 1000));
    assert!(!cooldown_blocks(&None, "p", 1000));
    assert!(antiflap_blocks(Some(1000), 1000 + OWNERSHIP_ANTIFLAP_MS - 1));
    assert!(!antiflap_blocks(Some(1000), 1000 + OWNERSHIP_ANTIFLAP_MS));
    assert!(!antiflap_blocks(None, 9999));
}

#[test]
fn force_reset_drops_holder_and_cooldown_leave_arms_both() {
    let mut inner = ShareInner {
        active_peer: Some("a".to_string()),
        controlled_by: Some("a".to_string()),
        control_cooldown: Some(("a".to_string(), 9999)),
        ..Default::default()
    };
    inner.force_reset_ownership();
    assert!(inner.active_peer.is_none());
    assert!(inner.controlled_by.is_none());
    assert!(inner.control_cooldown.is_none());

    let mut inner = ShareInner {
        active_peer: Some("a".to_string()),
        controlled_by: Some("a".to_string()),
        ..Default::default()
    };
    inner.note_ownership_leave("a", 5000);
    assert!(inner.active_peer.is_none());
    assert!(inner.controlled_by.is_none());
    let (id, until) = inner.control_cooldown.clone().expect("leave arms cooldown");
    assert_eq!(id, "a");
    assert_eq!(until, 5000 + CONTROL_COOLDOWN_MS);
    assert_eq!(inner.ownership_last_leave_ms.get("a"), Some(&5000));
    assert!(antiflap_blocks(inner.ownership_last_leave_ms.get("a").copied(), 5000 + 1));
}
