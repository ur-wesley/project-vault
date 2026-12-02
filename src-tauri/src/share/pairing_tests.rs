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
    let other = transcript(
        &[1u8; 32],
        &[2u8; 32],
        &[3u8; 32],
        &[4u8; 32],
        fa,
        "v2:sha256:cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
    );
    assert_ne!(derive_true_code(&[7u8; 32], &other).unwrap(), true_a);
    // Tap commitment binds the normalized code, not the pill index.
    let salt = [9u8; 32];
    let c1 = pick_commit("sid", &norm_code(&true_a), &salt);
    let c2 = pick_commit(
        "sid",
        &norm_code(a.iter().find(|c| *c != &true_a).unwrap()),
        &salt,
    );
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
