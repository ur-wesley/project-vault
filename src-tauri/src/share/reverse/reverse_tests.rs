use super::*;
use crate::share::frames::CHANNEL_ACK_TIMEOUT_MS;
use crate::share::state::ShareState;

fn ev_rel(dx: i32, dy: i32) -> InputEvent {
    InputEvent::MouseRel { dx, dy }
}

#[test]
fn poll_loop_dials_only_as_client() {
    use crate::share::state::ShareMode;
    assert!(should_poll(ShareMode::Client, true));
    assert!(!should_poll(ShareMode::Server, true));
    assert!(!should_poll(ShareMode::Off, true));
    assert!(!should_poll(ShareMode::Client, false));
    assert!(!should_poll(ShareMode::Server, false));
}

#[test]
fn push_notify_wakes_serve_channel_under_50ms() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let state = ShareState::default();
        let notify = peer_notify(&state, "client").expect("notify");
        let waiter = tokio::spawn(async move {
            notify.notified().await;
        });
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        let t0 = std::time::Instant::now();
        publish(&state, "client", ev_rel(5, -3));
        tokio::time::timeout(std::time::Duration::from_millis(50), waiter)
            .await
            .expect("push wake must happen in <50ms, never 1000ms")
            .expect("join");
        assert!(t0.elapsed().as_millis() < 50);
    });
}

#[test]
fn sequenced_drain_never_mutates_already_assigned_seq_on_motion() {
    let state = ShareState::default();
    publish(&state, "client", ev_rel(2, 0));
    let first = drain_sequenced(&state, "client", 10_000);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].seq, 1);

    // Publish more motion while seq 1 is still unacked: must get seq 2, NOT
    // mutate seq 1 in place (otherwise acking seq 1 would lose this motion!).
    publish(&state, "client", ev_rel(7, 1));
    let both = drain_sequenced(&state, "client", 10_010);
    assert_eq!(both.len(), 2);
    assert_eq!(both[0].seq, 1);
    assert_eq!(both[0].event, ev_rel(2, 0));
    assert_eq!(both[1].seq, 2);
    assert_eq!(both[1].event, ev_rel(7, 1));

    note_channel_ack(&state, "client", 1, 10_020);
    let remaining = drain_sequenced(&state, "client", 10_020);
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].seq, 2);
    assert_eq!(remaining[0].event, ev_rel(7, 1));
}

#[test]
fn server_epoch_change_resets_client_seq_tracker() {
    let state = ShareState::default();
    sync_server_epoch(&state, "srv", 10);
    let f1 = filter_new_frames(&state, "srv", vec![(50, ev_rel(1, 0))]);
    assert_eq!(f1.len(), 1);
    assert_eq!(channel_ack(&state, "srv"), 50);

    // Same epoch still deduplicates.
    sync_server_epoch(&state, "srv", 10);
    assert!(filter_new_frames(&state, "srv", vec![(1, ev_rel(1, 0))]).is_empty());

    // Server restarts with new epoch -> seq 1 is accepted immediately!
    sync_server_epoch(&state, "srv", 11);
    assert_eq!(channel_ack(&state, "srv"), 0);
    let f2 = filter_new_frames(&state, "srv", vec![(1, ev_rel(3, 4))]);
    assert_eq!(f2.len(), 1);
    assert_eq!(channel_ack(&state, "srv"), 1);
}

#[test]
fn sequenced_drain_resends_until_applied_ack() {
    let state = ShareState::default();
    publish(&state, "client", ev_rel(2, 0));
    publish(&state, "client", InputEvent::Enter { peer: "client".to_string(), edge: None });
    let first = drain_sequenced(&state, "client", 10_000);
    assert_eq!(first.len(), 2);
    assert!(first[0].seq >= 1 && first[1].seq == first[0].seq + 1);
    let resend = drain_sequenced(&state, "client", 10_100);
    assert_eq!(resend, first);
    note_channel_ack(&state, "client", first[0].seq, 10_200);
    let rest = drain_sequenced(&state, "client", 10_200);
    assert_eq!(rest.len(), 1);
    assert_eq!(rest[0].seq, first[1].seq);
    assert!(!enter_ack_confirmed(&state, "client"));
    note_channel_ack(&state, "client", first[1].seq, 10_300);
    assert!(enter_ack_confirmed(&state, "client"));
    assert!(drain_sequenced(&state, "client", 10_300).is_empty());
}

#[test]
fn trailing_motion_coalesces_in_outbox_before_drain() {
    let state = ShareState::default();
    publish(&state, "client", ev_rel(3, -2));
    publish(&state, "client", ev_rel(1, 1));
    assert_eq!(queued_len(&state, "client"), 1);
    let batch = drain(&state, "client");
    assert_eq!(batch, vec![ev_rel(4, -1)]);
}

#[test]
fn enter_overdue_only_past_ack_timeout_until_acked() {
    let state = ShareState::default();
    publish(&state, "client", InputEvent::Enter { peer: "client".to_string(), edge: None });
    let batch = drain_sequenced(&state, "client", 20_000);
    assert!(!channel_enter_overdue(&state, "client", 20_000 + CHANNEL_ACK_TIMEOUT_MS));
    assert!(channel_enter_overdue(&state, "client", 20_000 + CHANNEL_ACK_TIMEOUT_MS + 1));
    note_channel_ack(&state, "client", batch[0].seq, 20_000 + CHANNEL_ACK_TIMEOUT_MS + 2);
    assert!(enter_ack_confirmed(&state, "client"));
    assert!(!channel_enter_overdue(&state, "client", 99_999));
}

#[test]
fn control_request_queues_single_enter() {
    let state = ShareState::default();
    request_control(&state, "client", 1_000);
    assert_eq!(take_control_request(&state, "client"), Some(1_000));
    let batch = drain(&state, "client");
    assert_eq!(batch.len(), 1);
    assert!(matches!(batch[0], InputEvent::Enter { .. }));
}

#[test]
fn outbox_key_agrees_on_id_and_fingerprint() {
    let state = ShareState::default();
    state.lock().expect("lock").trusted_peers.push(crate::share::state::TrustedPeer {
        id: "client-pc".to_string(),
        fingerprint: "fp-client".to_string(),
        hostname: "peer-pc".to_string(),
        ip: "192.168.1.20".to_string(),
        first_seen: 0,
        port: 51234,
        mouse_enabled: true,
        keyboard_enabled: true,
        clipboard_enabled: true,
        audio_enabled: true,
        layout_position: None,
        addresses: Vec::new(),
        role_at_pair: String::new(),
        peer_mode: "client".to_string(),
    });
    publish(&state, "fp-client", ev_rel(2, 0));
    assert_eq!(queued_len(&state, "client-pc"), 1);
    assert_eq!(drain(&state, "client-pc"), vec![ev_rel(2, 0)]);
}

#[test]
fn drain_fresh_sequenced_coalesces_motion_and_avoids_resend_amplification() {
    let state = ShareState::default();
    publish(&state, "client", ev_rel(3, 1));
    publish(&state, "client", ev_rel(2, -1));
    let first = drain_fresh_sequenced(&state, "client", 10_000);
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].event, ev_rel(5, 0));
    // Subsequent fresh drain returns empty (no quadratic unacked amplification!)
    assert!(drain_fresh_sequenced(&state, "client", 10_004).is_empty());
    // While pending_unacked still holds the unacked item until ACK arrives.
    assert_eq!(pending_unacked(&state, "client").len(), 1);
}
