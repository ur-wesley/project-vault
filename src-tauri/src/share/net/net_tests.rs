use std::net::SocketAddr;

use super::handlers::apply_inbound_frame;
use super::*;

#[test]
fn spoofed_json_fingerprint_without_mtls_is_rejected() {
    let state = ShareState::default();
    {
        let mut inner = state.lock().expect("lock");
        inner.mode = ShareMode::Client;
        inner.trusted_peers.push(crate::share::state::TrustedPeer {
            id: "fp-trusted".to_string(),
            fingerprint: "fp-trusted".to_string(),
            hostname: "srv".to_string(),
            ip: "127.0.0.1".to_string(),
            first_seen: 0,
            port: 24800,
            mouse_enabled: true,
            keyboard_enabled: true,
            clipboard_enabled: true,
            audio_enabled: true,
            layout_position: None,
            role_at_pair: "controlled".to_string(),
            peer_mode: "server".to_string(),
            addresses: vec![],
        });
    }
    let addr: SocketAddr = "127.0.0.1:4000".parse().expect("addr");
    let spoofed_input = serde_json::json!({
        "kind": "input",
        "fingerprint": "fp-trusted",
        "event": { "type": "enter", "peer": "me" }
    });
    assert!(!apply_inbound_frame(&state, &spoofed_input, addr, None));
    assert!(state.lock().expect("lock").active_peer.is_none());

    let spoofed_audio = serde_json::json!({
        "kind": "audio",
        "packets": ["AA=="],
        "fingerprint": "fp-trusted",
    });
    assert!(!apply_inbound_frame(&state, &spoofed_audio, addr, None));

    assert!(apply_inbound_frame(&state, &spoofed_input, addr, Some("fp-trusted")));
    assert_eq!(state.lock().expect("lock").active_peer.as_deref(), Some("fp-trusted"));
}

fn block_on<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(f)
}

#[test]
fn mtls_roundtrip_presents_and_verifies_client_cert() {
    block_on(async {
        let srv_gen = tls::generate_cert().expect("srv cert");
        let srv_id = Arc::new(ServerIdentity {
            cert_der: srv_gen.cert_der,
            key_der: srv_gen.key_der,
            fingerprint: srv_gen.fingerprint,
        });
        let cli_gen = tls::generate_cert().expect("cli cert");
        let cli_id = Arc::new(ServerIdentity {
            cert_der: cli_gen.cert_der,
            key_der: cli_gen.key_der,
            fingerprint: cli_gen.fingerprint,
        });
        let config = server_config(&srv_id).expect("server_config");
        let listener = TcpListener::bind(("127.0.0.1", 0u16)).await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let acceptor = TlsAcceptor::from(config);
        let expected_cli_fp = cli_id.fingerprint.clone();
        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut server_tls = acceptor.accept(stream).await.expect("tls accept");
            let peer_fp = handlers::peer_cert_fingerprint(&server_tls);
            assert_eq!(peer_fp.as_deref(), Some(expected_cli_fp.as_str()));
            let _ = tokio::time::timeout(Duration::from_millis(500), read_frame(&mut server_tls)).await;
        });
        let presence = FramePresence {
            fingerprint: cli_id.fingerprint.clone(),
            mode: "client".to_string(),
            device: "test-pc".to_string(),
            port,
        };
        connect_tls("127.0.0.1", port, &srv_id.fingerprint, &presence, Some(&cli_id))
            .await
            .expect("mtls handshake");
        server.await.expect("server");
    });
}

#[test]
fn tls_handshake_stall_times_out() {
    block_on(async {
        let listener = TcpListener::bind(("127.0.0.1", 0u16)).await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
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
            connect_tls("127.0.0.1", port, &fp, &presence, None),
        )
        .await
        .expect("must resolve");
        let err = dial.expect_err("stalled handshake must fail");
        assert!(err.to_string().contains("timed out"), "unexpected: {err}");
    });
}

#[test]
fn note_peer_tracks_live_mode_and_refreshes_trusted() {
    let state = ShareState::default();
    state.lock().expect("lock").trusted_peers.push(crate::share::state::TrustedPeer {
        id: "fp-peer".to_string(),
        fingerprint: "fp-peer".to_string(),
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
    let addr: SocketAddr = "127.0.0.1:51234".parse().expect("addr");
    note_peer(
        &state,
        addr,
        &serde_json::json!({"kind": "calv", "ts": now_ms(), "port": 51234, "fingerprint": "fp-peer", "mode": "server", "device": "peer-pc"}),
        Some("fp-peer"),
    );
    let inner = state.lock().expect("lock");
    assert_eq!(inner.peers[0].peer_mode, "server");
    assert_eq!(inner.trusted_peers[0].peer_mode, "server");
}
