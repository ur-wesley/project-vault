use super::*;

#[test]
fn yank_threshold_frees_each_edge() {
    assert!(yanked_back(PeerEdge::Left, (LEAVE_ACCUM_PX, 0)));
    assert!(!yanked_back(PeerEdge::Left, (LEAVE_ACCUM_PX - 1, 0)));
    assert!(yanked_back(PeerEdge::Right, (-LEAVE_ACCUM_PX, 0)));
    assert!(yanked_back(PeerEdge::Above, (0, LEAVE_ACCUM_PX)));
    assert!(yanked_back(PeerEdge::Below, (0, -LEAVE_ACCUM_PX)));
    assert!(!yanked_back(PeerEdge::Left, (0, 500)));
}

#[test]
fn clip_rect_uses_monitor_origin() {
    let (w, h) = (1920, 1080);
    assert_eq!(clip_rect_for_edge(PeerEdge::Left, 1920, 0, w, h), (1920, 0, 1920 + CLIP_STRIP_PX, 1080));
    assert_eq!(clip_rect_for_edge(PeerEdge::Right, 1920, 0, w, h), (1920 + w - CLIP_STRIP_PX, 0, 1920 + w, 1080));
    assert!(!escaped_clip(1920 + 4, 500, PeerEdge::Left, 1920, 0, w, h));
    assert!(escaped_clip(1920 + 100, 500, PeerEdge::Left, 1920, 0, w, h));
}

#[test]
fn anchor_sits_inside_clip_strip_with_edge_threshold_clearance() {
    // ANCHOR_INSET_PX (4) > EDGE_THRESHOLD_PX (2) and < CLIP_STRIP_PX (8):
    // SetCursorPos(anchor) is never clamped by ClipCursor!
    const _: () = assert!(ANCHOR_INSET_PX > crate::share::input::EDGE_THRESHOLD_PX);
    const _: () = assert!(ANCHOR_INSET_PX < CLIP_STRIP_PX);
    let (ax, _) = entry_anchor(PeerEdge::Left, 0, 500, 1920, 1080);
    assert_eq!(ax, ANCHOR_INSET_PX);
    assert!(!escaped_clip(ax, 500, PeerEdge::Left, 0, 0, 1920, 1080));
}

#[test]
fn leave_peer_clears_holder_and_arms_cooldown() {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let state = ShareState::default();
        state.lock().unwrap().mode = ShareMode::Server;
        state.lock().unwrap().active_peer = Some("peer-1".into());
        leave_peer(&state, "peer-1", "test").await;
        let inner = state.lock().unwrap();
        assert!(inner.active_peer.is_none());
        assert!(inner.control_cooldown.is_some());
    });
}
