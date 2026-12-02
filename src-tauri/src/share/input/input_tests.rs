use super::platform::{is_borderless_fullscreen_style, outer_edge_at, MonitorRect};
use super::*;
use crate::share::state::{ShareState, TrustedPeer};

fn controlled_client(server_fp: &str) -> ShareState {
    let state = ShareState::default();
    {
        let mut inner = state.lock().expect("lock");
        inner.mode = ShareMode::Client;
        inner.trusted_peers.push(TrustedPeer {
            id: "server-pc".to_string(),
            fingerprint: server_fp.to_string(),
            hostname: "server-pc".to_string(),
            ip: "192.168.1.10".to_string(),
            first_seen: 0,
            port: crate::share::state::DEFAULT_SHARE_PORT,
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            addresses: Vec::new(),
            role_at_pair: String::new(),
            peer_mode: String::new(),
        });
    }
    state
}

#[test]
fn multimonitor_internal_bezel_does_not_trigger_outer_edge() {
    let left = MonitorRect { left: 0, top: 0, right: 1920, bottom: 1080 };
    let right = MonitorRect { left: 1920, top: 0, right: 3840, bottom: 1080 };
    let mons = [left, right];

    // Crossing the shared bezel between monitors (1919 or 1920) is NOT an outer edge.
    assert_eq!(outer_edge_at(1919, 500, &mons), None);
    assert_eq!(outer_edge_at(1920, 500, &mons), None);
    // True outer edges trigger.
    assert_eq!(outer_edge_at(0, 500, &mons), Some(PeerEdge::Left));
    assert_eq!(outer_edge_at(3839, 500, &mons), Some(PeerEdge::Right));
    assert_eq!(outer_edge_at(2500, 0, &mons), Some(PeerEdge::Above));
    assert_eq!(outer_edge_at(500, 1079, &mons), Some(PeerEdge::Below));
}

#[test]
fn maximized_standard_window_is_not_treated_as_fullscreen_game() {
    // WS_OVERLAPPEDWINDOW | WS_MAXIMIZE = 0x01CF0000 -> has WS_CAPTION + WS_THICKFRAME
    assert!(!is_borderless_fullscreen_style(0x01CF_0000));
    // True borderless popup game: WS_POPUP (0x80000000) without WS_CAPTION / WS_THICKFRAME
    assert!(is_borderless_fullscreen_style(0x8000_0000));
}

#[test]
fn enter_records_controller_and_leave_clears_everything() {
    let state = controlled_client("fp-server");
    apply_remote_event(&state, InputEvent::Enter { peer: "client-pc".to_string(), edge: None }, "fp-server")
        .expect("enter applies");
    {
        let inner = state.lock().expect("lock");
        assert_eq!(inner.active_peer.as_deref(), Some("server-pc"));
        assert_eq!(inner.controlled_by.as_deref(), Some("server-pc"));
    }
    apply_remote_event(&state, InputEvent::Leave { peer: "server-pc".to_string() }, "fp-server")
        .expect("leave applies");
    let inner = state.lock().expect("lock");
    assert!(inner.active_peer.is_none());
    assert!(inner.controlled_by.is_none());
    assert!(inner.control_cooldown.is_some());
}

#[test]
fn second_enter_while_held_is_ignored_single_holder() {
    let state = controlled_client("fp-server");
    state.lock().expect("lock").trusted_peers.push(TrustedPeer {
        id: "other-pc".to_string(),
        fingerprint: "fp-other".to_string(),
        hostname: "other-pc".to_string(),
        ip: "192.168.1.11".to_string(),
        first_seen: 0,
        port: crate::share::state::DEFAULT_SHARE_PORT,
        mouse_enabled: true,
        keyboard_enabled: true,
        clipboard_enabled: true,
        audio_enabled: true,
        layout_position: None,
        addresses: Vec::new(),
        role_at_pair: String::new(),
        peer_mode: String::new(),
    });
    apply_remote_event(&state, InputEvent::Enter { peer: "client-pc".to_string(), edge: None }, "fp-server").unwrap();
    apply_remote_event(&state, InputEvent::Enter { peer: "client-pc".to_string(), edge: None }, "fp-other").unwrap();
    let inner = state.lock().expect("lock");
    assert_eq!(inner.active_peer.as_deref(), Some("server-pc"));
}

#[test]
fn servers_never_inject_single_controller() {
    let state = ShareState::default();
    state.lock().expect("lock").mode = ShareMode::Server;
    apply_remote_event(&state, InputEvent::Enter { peer: "other".to_string(), edge: None }, "fp-other").unwrap();
    let inner = state.lock().expect("lock");
    assert!(inner.active_peer.is_none());
    assert!(inner.controlled_by.is_none());
}

#[test]
fn enter_guard_refuses_futile_claims() {
    assert!(!can_enter_peer("server", true, true));
    assert!(can_enter_peer("client", true, true));
    assert!(!can_enter_peer("client", false, false));
    assert!(can_enter_peer("client", true, false));
}

#[test]
fn held_inputs_pair_down_up_and_drain_leftovers() {
    let mut held = HeldInputs::default();
    held.note_key(0xA2, 0xE0, true);
    held.note_key(0xA2, 0xE0, false);
    held.note_button(MouseButton::Left, true);
    held.note_button(MouseButton::Left, false);
    assert_eq!(held.drain(), (Vec::new(), Vec::new(), Vec::new()));
    let mut held2 = HeldInputs::default();
    held2.note_key(0xA3, 0xE4, true);
    let (_vks, hids, _btns) = held2.drain();
    assert_eq!(hids, vec![0xE4]);
}

#[test]
fn blocked_matcher_hits_title_app_and_exe() {
    let matcher = BlockedMatcher::new(&["OBS".into(), "game.exe".into()]);
    assert!(matcher.matches("", "OBS Studio", ""));
    assert!(matcher.matches("", "", "GAME.EXE"));
    assert!(!matcher.matches("Notepad", "", "notepad.exe"));
    assert_eq!(exe_basename("C:\\Games\\game.exe"), "game.exe");
}

#[test]
fn entry_warp_point_places_cursor_on_opposite_edge_inside_bounds() {
    let mons = [MonitorRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    }];
    assert_eq!(platform::entry_warp_point(PeerEdge::Right, &mons), Some((16, 540)));
    assert_eq!(platform::entry_warp_point(PeerEdge::Left, &mons), Some((1903, 540)));
    assert_eq!(platform::outward_push_on_edge(PeerEdge::Left, -12, 0), 12);
    assert_eq!(platform::outward_push_on_edge(PeerEdge::Left, 12, 0), 0);
}

#[test]
fn enter_refused_when_client_disallows_both_mouse_and_keyboard() {
    let state = controlled_client("fp-server");
    {
        let mut inner = state.lock().unwrap();
        inner.conditions.allow_mouse = false;
        inner.conditions.allow_keyboard = false;
    }
    apply_remote_event(
        &state,
        InputEvent::Enter {
            peer: "client-pc".to_string(),
            edge: Some(PeerEdge::Right),
        },
        "fp-server",
    )
    .unwrap();
    let inner = state.lock().unwrap();
    assert!(inner.active_peer.is_none());
    assert!(inner.controlled_by.is_none());
}
