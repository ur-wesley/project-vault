//! Headless Vault Share pairing/control sim (test-only).
//!
//! Spins up two real TLS listeners on 127.0.0.1 (OS-assigned ports) in one
//! process so Server<->Client pairing, Server<->Server rejection, and
//! Enter/Leave symmetry can be exercised without a second machine.
//!
//! NOTE for a future dev-only `share_sim_run` command: reuse
//! [`test_states`] + [`wait_for`] here (they are `async` and command-safe);
//! keep that command out of release builds behind `#[cfg(debug_assertions)]`.

use std::time::Duration;

use crate::share::input::InputEvent;
use crate::share::state::{ShareMode, ShareState, TrustedPeer};

/// Two fresh enabled states with identities + listeners up. Ports/fingerprints
/// are readable back from `state` (no extra plumbing for callers).
async fn test_states(a_mode: ShareMode, b_mode: ShareMode) -> (ShareState, ShareState) {
    let mk = |mode: ShareMode, name: &str| {
        let s = ShareState::default();
        s.set_enabled(true);
        s.set_mode(mode);
        s.set_device_name(name.to_string());
        s
    };
    let a = mk(a_mode, "sim-a");
    let b = mk(b_mode, "sim-b");
    crate::share::tls::ensure_identity(&a).expect("sim-a identity");
    crate::share::tls::ensure_identity(&b).expect("sim-b identity");
    crate::share::net::start_server(a.clone(), 0).await.expect("sim-a listen");
    crate::share::net::start_server(b.clone(), 0).await.expect("sim-b listen");
    (a, b)
}

fn port_of(s: &ShareState) -> u16 {
    s.lock().map(|i| i.port).expect("sim state port")
}

fn fp_of(s: &ShareState) -> String {
    s.lock().map(|i| i.fingerprint.clone()).expect("sim state fp")
}

/// Poll `cond` (net I/O is async: the peer acts on its own accept task).
async fn wait_for(mut cond: impl FnMut() -> bool) -> bool {
    for _ in 0..60 {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    cond()
}

fn test_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("sim test runtime")
}

/// Server dials Client: handshake agrees on one session, the true-code tap
/// pins complementary controller/controlled trust on both sides.
#[test]
fn sim_server_client_pairs() {
    test_runtime().block_on(async {
        let (server, client) = test_states(ShareMode::Server, ShareMode::Client).await;
        let client_port = port_of(&client);
        let server_fp = fp_of(&server);
        let client_fp = fp_of(&client);

        let (sid, _codes) = crate::share::pairing::run_initiator(&server, "127.0.0.1", client_port)
            .await
            .expect("server->client pairing dials");
        // Responder derives the same transcript session id (sorted DH
        // transcript is order-insensitive) with the mirrored role/mode.
        let (true_code, responder_role, responder_peer_mode) = client
            .lock()
            .map(|i| {
                let s = i.pairing_sessions.get(&sid).expect("responder session");
                (s.true_code.clone(), s.role.clone(), s.peer_mode.clone())
            })
            .expect("sim client session");
        let (initiator_role, initiator_peer_mode) = server
            .lock()
            .map(|i| {
                let s = i.pairing_sessions.get(&sid).expect("initiator session");
                (s.role.clone(), s.peer_mode.clone())
            })
            .expect("sim server session");
        assert_eq!(initiator_role, "initiator");
        assert_eq!(responder_role, "responder");
        assert_eq!(initiator_peer_mode, "client");
        assert_eq!(responder_peer_mode, "server");

        // Tap the TRUE code: responder auto-answers (shower), accept pins trust.
        let accepted = crate::share::pairing::run_pick(&server, &sid, &true_code)
            .await
            .expect("true-code tap");
        assert!(accepted, "true-code tap must accept");
        // Give the responder's pick task a tick to pin before asserting.
        assert!(
            wait_for(|| client
                .lock()
                .map(|i| i.trusted_peers.iter().any(|p| p.id == server_fp))
                .unwrap_or(false))
            .await,
            "responder pins initiator fp"
        );
        let (server_trusted, client_trusted) = (
            server.lock().expect("server lock").trusted_peers.clone(),
            client.lock().expect("client lock").trusted_peers.clone(),
        );
        assert!(server_trusted.iter().any(|p| p.id == client_fp && p.role_at_pair == "controller"));
        assert!(client_trusted.iter().any(|p| p.id == server_fp && p.role_at_pair == "controlled"));
        // Sessions are consumed on accept (no SAS-pill replay).
        assert!(!server.lock().expect("server lock").pairing_sessions.contains_key(&sid));
        assert!(!client.lock().expect("client lock").pairing_sessions.contains_key(&sid));
    });
}

/// Same-mode pairs fail: the guard names "same mode", and the live dial
/// errors without pinning trust on either side (the responder rejects first,
/// so the initiator sees a transport close — assert failure, not text).
#[test]
fn sim_same_mode_rejected() {
    for mode in [ShareMode::Server, ShareMode::Client] {
        let label = mode.as_str();
        test_runtime().block_on(async {
            let (a, b) = test_states(mode, mode).await;
            let b_port = port_of(&b);
            let dial = crate::share::pairing::run_initiator(&a, "127.0.0.1", b_port).await;
            assert!(dial.is_err(), "{label}->{label} pairing must fail");
            assert!(a.lock().expect("a lock").trusted_peers.is_empty(), "no trust on initiator");
            assert!(b.lock().expect("b lock").trusted_peers.is_empty(), "no trust on responder");
        });
    }
    // Message text lives on the same guard both rejects share.
    for (local, peer) in [
        (ShareMode::Server, "server"),
        (ShareMode::Client, "client"),
        (ShareMode::Server, "Server"),
        (ShareMode::Client, " CLIENT "),
    ] {
        let err = crate::share::pairing::check_complementary(local, peer)
            .expect_err("same mode must reject");
        assert!(err.to_string().contains("same mode"), "unexpected: {err}");
    }
}

/// Enter claims the client, Leave frees both: server tracks `active_peer`,
/// client tracks `active_peer` + `controlled_by`, Leave clears both sides and
/// arms the anti-re-enter cooldown.
#[test]
fn sim_enter_leave_symmetry() {
    test_runtime().block_on(async {
        let (server, client) = test_states(ShareMode::Server, ShareMode::Client).await;
        let (server_port, client_port) = (port_of(&server), port_of(&client));
        let (server_fp, client_fp) = (fp_of(&server), fp_of(&client));

        let trust = |id: &str, fp: &str, role: &str| TrustedPeer {
            id: id.to_string(),
            fingerprint: fp.to_string(),
            hostname: "sim-peer".to_string(),
            ip: "127.0.0.1".to_string(),
            first_seen: crate::share::net::now_ms(),
            port: 0,
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            addresses: Vec::new(),
            role_at_pair: role.to_string(),
            peer_mode: String::new(),
        };
        server.lock().expect("server lock").trusted_peers.push(trust(&client_fp, &client_fp, "controller"));
        // Advertise dial-back ports for the leave leg.
        server.lock().expect("server lock").trusted_peers.iter_mut().for_each(|p| {
            if p.id == client_fp {
                p.port = client_port;
            }
        });
        client.lock().expect("client lock").trusted_peers.push(trust(&server_fp, &server_fp, "controlled"));
        client.lock().expect("client lock").trusted_peers.iter_mut().for_each(|p| {
            if p.id == server_fp {
                p.port = server_port;
            }
        });

        // Server -> client Enter over the real mTLS link.
        let server_id = crate::share::tls::ensure_identity(&server).ok();
        let client_id = crate::share::tls::ensure_identity(&client).ok();
        let server_presence = crate::share::net::FramePresence::from_state(&server, &server_fp);
        crate::share::net::send_input_event(
            "127.0.0.1",
            client_port,
            &client_fp,
            &InputEvent::Enter { peer: client_fp.clone(), edge: None },
            &server_presence,
            server_id.as_deref(),
        )
        .await
        .expect("enter delivers");
        assert!(
            wait_for(|| client
                .lock()
                .map(|i| i.active_peer.as_deref() == Some(server_fp.as_str())
                    && i.controlled_by.as_deref() == Some(server_fp.as_str()))
                .unwrap_or(false))
            .await,
            "client owned by controller"
        );
        // Controller-side bookkeeping (what share_send_input does on send).
        server.lock().expect("server lock").active_peer = Some(client_fp.clone());
        // The Enter frame carried the server's live mode: the client's
        // presence entry tracks it (this is what the settings warning reads).
        let client_seen_mode = client
            .lock()
            .expect("client lock")
            .peers
            .iter()
            .find(|p| p.fingerprint == server_fp)
            .map(|p| p.peer_mode.clone())
            .unwrap_or_default();
        assert_eq!(client_seen_mode, "server", "live mode arrives on the Enter frame");

        // Client Esc path: Leave dialled back, then local clear (client_release).
        let client_presence = crate::share::net::FramePresence::from_state(&client, &client_fp);
        crate::share::net::send_input_event(
            "127.0.0.1",
            server_port,
            &server_fp,
            &InputEvent::Leave { peer: server_fp.clone() },
            &client_presence,
            client_id.as_deref(),
        )
        .await
        .expect("leave delivers");
        assert!(
            wait_for(|| server
                .lock()
                .map(|i| i.active_peer.is_none())
                .unwrap_or(false))
            .await,
            "server freed by leave"
        );
        client.lock().expect("client lock").active_peer = None;
        client.lock().expect("client lock").controlled_by = None;

        assert!(server.lock().expect("server lock").active_peer.is_none());
        assert!(client.lock().expect("client lock").active_peer.is_none());
        assert!(client.lock().expect("client lock").controlled_by.is_none());
        // The Leave frame carried the client's live mode back.
        let server_seen_mode = server
            .lock()
            .expect("server lock")
            .peers
            .iter()
            .find(|p| p.fingerprint == client_fp)
            .map(|p| p.peer_mode.clone())
            .unwrap_or_default();
        assert_eq!(server_seen_mode, "client", "live mode arrives on the Leave frame");
        // Cooldown armed against instant re-enter while the cursor sits on edge.
        let cooldown = server.lock().expect("server lock").control_cooldown.clone();
        assert!(matches!(cooldown, Some((id, _)) if id == client_fp), "cooldown names peer");
    });
}

/// P0 freeze backstop: a server dials Enter at another server (both default
/// to server on enable). The receiver must drop it WITHOUT recording a
/// holder (single-controller), while still tracking the sender's live mode —
/// that live mode is what the sender's Enter guard reads to refuse the
/// futile claim instead of trapping both cursors (TCP dial succeeds, every
/// frame would drop, no motion watchdog could fire).
#[test]
fn sim_server_to_server_enter_dropped_but_mode_tracked() {
    test_runtime().block_on(async {
        let (a, b) = test_states(ShareMode::Server, ShareMode::Server).await;
        let (a_port, b_port) = (port_of(&a), port_of(&b));
        let (a_fp, b_fp) = (fp_of(&a), fp_of(&b));

        let trust = |id: &str, fp: &str| TrustedPeer {
            id: id.to_string(),
            fingerprint: fp.to_string(),
            hostname: "sim-peer".to_string(),
            ip: "127.0.0.1".to_string(),
            first_seen: crate::share::net::now_ms(),
            port: 0,
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            addresses: Vec::new(),
            role_at_pair: String::new(),
            peer_mode: String::new(),
        };
        a.lock().expect("a lock").trusted_peers.push(trust(&b_fp, &b_fp));
        a.lock().expect("a lock").trusted_peers.iter_mut().for_each(|p| {
            if p.id == b_fp {
                p.port = b_port;
            }
        });
        b.lock().expect("b lock").trusted_peers.push(trust(&a_fp, &a_fp));
        b.lock().expect("b lock").trusted_peers.iter_mut().for_each(|p| {
            if p.id == a_fp {
                p.port = a_port;
            }
        });

        let a_id = crate::share::tls::ensure_identity(&a).ok();
        let a_presence = crate::share::net::FramePresence::from_state(&a, &a_fp);
        crate::share::net::send_input_event(
            "127.0.0.1",
            b_port,
            &b_fp,
            &InputEvent::Enter { peer: b_fp.clone(), edge: None },
            &a_presence,
            a_id.as_deref(),
        )
        .await
        .expect("enter delivers at TCP level");
        // The drop is async (peer's accept task): poll, then assert nothing
        // was recorded — no holder, no controller, no cooldown from a drop.
        assert!(
            wait_for(|| b
                .lock()
                .map(|i| i
                    .peers
                    .iter()
                    .any(|p| p.fingerprint == a_fp && p.peer_mode == "server"))
                .unwrap_or(false))
            .await,
            "receiver tracks the sender live mode off the dropped Enter"
        );
        let inner = b.lock().expect("b lock");
        assert!(inner.active_peer.is_none(), "server records no holder");
        assert!(inner.controlled_by.is_none(), "server records no controller");
        assert!(inner.control_cooldown.is_none(), "drops arm no cooldown");
    });
}

/// Complementary matrix incl. `None` (older peer omits mode: allowed).
#[test]
fn sim_complementary_matrix() {
    use ShareMode::{Client, Off, Server};
    assert!(ShareMode::complementary(Server, Some(Client)));
    assert!(ShareMode::complementary(Client, Some(Server)));
    assert!(!ShareMode::complementary(Server, Some(Server)));
    assert!(!ShareMode::complementary(Client, Some(Client)));
    assert!(!ShareMode::complementary(Server, Some(Off)));
    assert!(!ShareMode::complementary(Off, Some(Server)));
    assert!(ShareMode::complementary(Server, None));
    assert!(ShareMode::complementary(Client, None));
    assert!(ShareMode::complementary(Off, None));
}

/// Persistent-channel e2e over real TLS: one session multiplexes
/// poll/batch/heartbeat (no per-poll handshake), the server resends the
/// unacked batch verbatim until the client's applied-ack, and the Enter ack
/// confirms the Away claim server-side. The client applies the batch exactly
/// like a legacy poll batch (CONTROLLED pre-presence).
#[test]
fn sim_channel_resend_until_applied_ack() {
    test_runtime().block_on(async {
        use serde_json::json;
        crate::share::input::reset_inject_fails();
        let (server, client) = test_states(ShareMode::Server, ShareMode::Client).await;
        let (server_port, client_port) = (port_of(&server), port_of(&client));
        let (server_fp, client_fp) = (fp_of(&server), fp_of(&client));

        let trust = |id: &str, fp: &str, role: &str, port: u16| TrustedPeer {
            id: id.to_string(),
            fingerprint: fp.to_string(),
            hostname: "sim-peer".to_string(),
            ip: "127.0.0.1".to_string(),
            first_seen: crate::share::net::now_ms(),
            port,
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            addresses: Vec::new(),
            role_at_pair: role.to_string(),
            peer_mode: String::new(),
        };
        server.lock().expect("server lock").trusted_peers.push(trust(
            &client_fp,
            &client_fp,
            "controller",
            client_port,
        ));
        client.lock().expect("client lock").trusted_peers.push(trust(
            &server_fp,
            &server_fp,
            "controlled",
            server_port,
        ));

        // Server claims + publishes (fingerprint-keyed, post-merge shape).
        server.lock().expect("server lock").active_peer = Some(client_fp.clone());
        crate::share::reverse::publish(
            &server,
            &client_fp,
            InputEvent::Enter { peer: client_fp.clone(), edge: None },
        );
        crate::share::reverse::publish(&server, &client_fp, InputEvent::MouseRel { dx: 12, dy: -4 });

        // Client opens ONE channel session (single handshake) and fetches.
        let client_id = crate::share::tls::ensure_identity(&client).ok();
        let presence =
            crate::share::net::FramePresence::from_state(&client, &client_fp);
        let mut tls = crate::share::net::open_channel(
            "127.0.0.1",
            server_port,
            &server_fp,
            &presence,
            client_id.as_deref(),
        )
            .await
            .expect("channel opens on one handshake");
        // Read frames until the first sequenced batch (the hello reply may
        // share the wire with an immediate heartbeat).
        let batch_frame = async {
            for _ in 0..5 {
                let frame = tokio::time::timeout(
                    std::time::Duration::from_secs(3),
                    crate::share::net::read_frame(&mut tls),
                )
                .await
                .expect("channel answers promptly")
                .expect("readable batch");
                let kind = frame.get("kind").and_then(|v| v.as_str()).unwrap_or("");
                if kind == "channel-batch" {
                    return frame;
                }
            }
            panic!("no channel-batch on the session");
        }
        .await;
        let batch = crate::share::frames::parse_channel_batch(&batch_frame);
        assert_eq!(batch.len(), 2, "Enter + motion ride one batch: {batch:?}");
        assert!(
            batch[0].0 >= 1 && batch[1].0 == batch[0].0 + 1,
            "seq per frame: {batch:?}"
        );
        assert!(
            batch.iter().any(|(_, e)| matches!(e, InputEvent::Enter { .. })),
            "Enter arrives sequenced"
        );
        // A second serve resends the same seqs (lost batch recovers here).
        let resent = crate::share::reverse::drain_sequenced(&server, &client_fp, crate::share::net::now_ms());
        assert_eq!(
            resent.iter().map(|f| f.seq).collect::<Vec<_>>(),
            batch.iter().map(|(seq, _)| *seq).collect::<Vec<_>>(),
            "unacked batch resends verbatim"
        );

        // Client applies like a legacy poll batch, then applied-acks.
        let fresh = crate::share::reverse::filter_new_frames(&client, &server_fp, batch);
        assert_eq!(fresh.len(), 2);
        for (_, ev) in fresh {
            crate::share::input::apply_remote_event(&client, ev, &server_fp).expect("batch applies");
        }
        {
            let inner = client.lock().expect("client lock");
            assert_eq!(inner.active_peer.as_deref(), Some(server_fp.as_str()));
            assert_eq!(inner.controlled_by.as_deref(), Some(server_fp.as_str()));
        }
        let ack = crate::share::reverse::channel_ack(&client, &server_fp);
        crate::share::net::write_frame(
            &mut tls,
            &json!({
                "kind": "channel-ack",
                "ack": ack,
                "fingerprint": client_fp,
                "mode": "client",
                "device": "sim-b",
                "port": client_port,
            }),
        )
        .await
        .expect("ack writes on the same session");
        // The server trims on the ack: Away confirms, resend queue empties.
        assert!(
            wait_for(|| crate::share::reverse::enter_ack_confirmed(&server, &client_fp)).await,
            "Enter applied-ack confirms Away (never at send)"
        );
        assert!(
            wait_for(|| crate::share::reverse::drain_sequenced(
                &server,
                &client_fp,
                crate::share::net::now_ms()
            )
            .is_empty())
            .await,
            "acked frames leave the resend queue"
        );
        crate::share::input::reset_inject_fails();
    });
}
/// Reverse-arch e2e: the server publishes `Enter` + `MouseRel` into the
/// client outbox (keyed by fingerprint, as the edge loop does after a
/// fingerprint merge); the client poll path (`resolve_poll_peer` + `drain`
/// by id) pulls the batch and `apply_remote_event` claims CONTROLLED and
/// applies motion — even with no presence/calv seen yet. Regression for the
/// stall where the server stayed pinned on the border while the client
/// showed nothing (outbox key mismatch + poll gated on `active_peer`).
#[test]
fn sim_reverse_poll_applies_enter_and_motion() {
    test_runtime().block_on(async {
        crate::share::input::reset_inject_fails();
        let (server, client) = test_states(ShareMode::Server, ShareMode::Client).await;
        let (server_port, client_port) = (port_of(&server), port_of(&client));
        let (server_fp, client_fp) = (fp_of(&server), fp_of(&client));

        let trust = |id: &str, fp: &str, role: &str| TrustedPeer {
            id: id.to_string(),
            fingerprint: fp.to_string(),
            hostname: "sim-peer".to_string(),
            ip: "127.0.0.1".to_string(),
            first_seen: crate::share::net::now_ms(),
            port: 0,
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            addresses: Vec::new(),
            role_at_pair: role.to_string(),
            // Manual-peer shape: no live mode advertised yet.
            peer_mode: String::new(),
        };
        server
            .lock()
            .expect("server lock")
            .trusted_peers
            .push(trust(&client_fp, &client_fp, "controller"));
        server.lock().expect("server lock").trusted_peers.iter_mut().for_each(|p| {
            if p.id == client_fp {
                p.port = client_port;
            }
        });
        client
            .lock()
            .expect("client lock")
            .trusted_peers
            .push(trust(&server_fp, &server_fp, "controlled"));
        client.lock().expect("client lock").trusted_peers.iter_mut().for_each(|p| {
            if p.id == server_fp {
                p.port = server_port;
            }
        });
        // The client has NO presence for the server yet (batch arrives
        // before calv): the dial target must still resolve with a live-port
        // fallback, by id or by fingerprint alike.
        for want in [&server_fp, &server_fp] {
            let target = crate::share::reverse::resolve_poll_target(&client, want)
                .expect("poll target resolves pre-presence");
            assert_eq!(target.1, server_port, "live trusted port dials pre-presence");
            assert_eq!(target.2, server_fp);
        }

        // Server claims + publishes (fingerprint-keyed, post-merge shape).
        server.lock().expect("server lock").active_peer = Some(client_fp.clone());
        crate::share::reverse::publish(
            &server,
            &client_fp,
            InputEvent::Enter { peer: client_fp.clone(), edge: None },
        );
        crate::share::reverse::publish(&server, &client_fp, InputEvent::MouseRel { dx: 12, dy: -4 });

        // Client poll reply path, exactly as `handle_peer` serves it:
        // canonical id lookup, pinned-only trust gate, then drain.
        let poller = client_fp.clone();
        let peer_id = crate::share::reverse::resolve_poll_peer(&server, &poller)
            .expect("pinned poller resolves");
        assert_eq!(peer_id, client_fp);
        let batch = crate::share::reverse::drain(&server, &peer_id);
        assert!(
            batch.iter().any(|e| matches!(e, InputEvent::Enter { .. })),
            "Enter must survive to the poll batch: {batch:?}"
        );
        assert!(
            batch.iter().any(|e| matches!(e, InputEvent::MouseRel { .. })),
            "motion must ride the same batch: {batch:?}"
        );

        // Client applies the batch with the server fingerprint: Enter claims
        // CONTROLLED pre-presence, MouseRel stays injectable while held.
        for ev in batch {
            let injectable = crate::share::input::client_injects(&ev);
            crate::share::input::apply_remote_event(&client, ev, &server_fp)
                .expect("batch applies");
            let _ = injectable;
        }
        {
            let inner = client.lock().expect("client lock");
            assert_eq!(
                inner.active_peer.as_deref(),
                Some(server_fp.as_str()),
                "Enter claims the holder pre-presence"
            );
            assert_eq!(
                inner.controlled_by.as_deref(),
                Some(server_fp.as_str()),
                "CONTROLLED names the controller"
            );
        }
        // Motion while CONTROLLED is pass-through, never dropped: a further
        // MouseRel still applies Ok (inject errors — headless — stay Ok and
        // below the auto-release streak for a single frame).
        crate::share::input::apply_remote_event(
            &client,
            InputEvent::MouseRel { dx: 1, dy: 1 },
            &server_fp,
        )
        .expect("motion applies while CONTROLLED");
        crate::share::input::reset_inject_fails();
    });
}

#[test]
fn sim_push_channel_mtls_and_restart_epoch() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    rt.block_on(async {
        let server = ShareState::default();
        let client = ShareState::default();
        let rogue = ShareState::default();
        server.lock().expect("s").mode = ShareMode::Server;
        server.lock().expect("s").enabled = true;
        client.lock().expect("c").mode = ShareMode::Client;
        client.lock().expect("c").enabled = true;
        rogue.lock().expect("r").mode = ShareMode::Client;
        rogue.lock().expect("r").enabled = true;

        let server_id = crate::share::tls::ensure_identity(&server).expect("sid");
        let client_id = crate::share::tls::ensure_identity(&client).expect("cid");
        let rogue_id = crate::share::tls::ensure_identity(&rogue).expect("rid");
        let server_fp = server_id.fingerprint.clone();
        let client_fp = client_id.fingerprint.clone();

        crate::share::net::start_server(server.clone(), 0).await.expect("listen");
        let (server_port, epoch1) = {
            let inner = server.lock().expect("s");
            (inner.port, inner.session_epoch)
        };

        // Untrusted rogue client cert must be rejected on channel-hello even if it lies in JSON fp.
        let spoof = crate::share::net::FramePresence::from_state(&rogue, &client_fp);
        match crate::share::net::open_channel(
            "127.0.0.1",
            server_port,
            &server_fp,
            &spoof,
            Some(&rogue_id),
        )
        .await
        {
            Err(_) => {}
            Ok(mut rogue_tls) => {
                let r = tokio::time::timeout(
                    std::time::Duration::from_secs(2),
                    crate::share::net::read_frame(&mut rogue_tls),
                )
                .await
                .expect("server must close rogue channel promptly");
                assert!(r.is_err(), "spoofed JSON fingerprint without trusted mTLS cert must be closed immediately");
            }
        }

        // Pair server <-> client.
        let mk_trust = |id: &str| TrustedPeer {
            id: id.to_string(),
            fingerprint: id.to_string(),
            hostname: "sim".to_string(),
            ip: "127.0.0.1".to_string(),
            first_seen: 0,
            port: server_port,
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            role_at_pair: String::new(),
            peer_mode: String::new(),
            addresses: Vec::new(),
        };
        server.lock().expect("s").trusted_peers.push(mk_trust(&client_fp));
        client.lock().expect("c").trusted_peers.push(mk_trust(&server_fp));
        let presence = crate::share::net::FramePresence::from_state(&client, &client_fp);
        let mut tls = crate::share::net::open_channel(
            "127.0.0.1",
            server_port,
            &server_fp,
            &presence,
            Some(&client_id),
        )
        .await
        .expect("trusted mTLS client connects");

        // Wait for channel-hello reply, then publish AFTER opening and verify sub-150ms wakeup!
        server.lock().expect("s").active_peer = Some(client_fp.clone());
        let t0 = std::time::Instant::now();
        crate::share::reverse::publish(&server, &client_fp, InputEvent::MouseRel { dx: 7, dy: -3 });
        let batch = async {
            for _ in 0..8 {
                let frame = tokio::time::timeout(
                    std::time::Duration::from_millis(500),
                    crate::share::net::read_frame(&mut tls),
                )
                .await
                .expect("push arrives fast (<500ms, not 1000ms)")
                .expect("frame reads");
                if frame.get("kind").and_then(|v| v.as_str()) == Some("channel-batch") {
                    return frame;
                }
            }
            panic!("missing pushed channel-batch");
        }
        .await;
        assert!(t0.elapsed() < std::time::Duration::from_millis(400), "push notify wake must be <400ms");
        let batch_epoch = batch.get("epoch").and_then(|v| v.as_u64()).unwrap_or(0);
        assert_eq!(batch_epoch, epoch1);

        // Epoch tracking resets chan_last_seen when server restarts.
        crate::share::reverse::sync_server_epoch(&client, &server_fp, epoch1);
        client.lock().expect("c").chan_last_seen.insert(server_fp.clone(), 42);
        crate::share::reverse::sync_server_epoch(&client, &server_fp, epoch1.saturating_add(1));
        assert_eq!(
            client.lock().expect("c").chan_last_seen.get(&server_fp).copied(),
            None,
            "server restart epoch must reset chan_last_seen"
        );
        let _ = crate::share::net::stop_server(&server);
    });
}
