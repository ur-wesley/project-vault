use super::*;

#[test]
fn esc_always_releases_regardless_of_lock_key() {
    assert!(is_release_vk(0x1B, 0));
    assert!(is_release_vk(0x1B, 0x51));
    assert!(is_release_vk(0x51, 0x51));
    assert!(!is_release_vk(0x51, 0));
    assert!(!is_release_vk(0x41, 0x51));
    assert!(!is_release_vk(0x0D, 0));
}

#[test]
fn lock_vk_parses_common_labels() {
    assert_eq!(parse_lock_vk(""), 0);
    assert_eq!(parse_lock_vk("Escape"), 0x1B);
    assert_eq!(parse_lock_vk("esc"), 0x1B);
    assert_eq!(parse_lock_vk("F12"), 0x6F + 12);
    assert_eq!(parse_lock_vk("f1"), 0x6F + 1);
    assert_eq!(parse_lock_vk("q"), u32::from(b'Q'));
    assert_eq!(parse_lock_vk("Ctrl+Alt+Q"), u32::from(b'Q'));
    assert_eq!(parse_lock_vk("shift f9"), 0x6F + 9);
    assert_eq!(parse_lock_vk("???"), 0);
}

#[test]
fn warp_filter_drops_only_the_exact_anchor_pixel() {
    assert!(is_warp_sample(1, 500, Some((1, 500))));
    assert!(!is_warp_sample(0, 500, Some((1, 500))));
    assert!(!is_warp_sample(2, 500, Some((1, 500))));
    assert!(!is_warp_sample(1, 499, Some((1, 500))));
    assert!(!is_warp_sample(1, 501, Some((1, 500))));
    assert!(!is_warp_sample(1, 500, None));
}

#[test]
fn controlled_client_keeps_local_keys_live_except_custom_lock_hotkey() {
    assert_eq!(client_key_disposition(false, true, 0x41, 0), KeyDisposition::Pass);
    assert_eq!(client_key_disposition(false, false, 0x41, 0), KeyDisposition::Pass);
    assert_eq!(client_key_disposition(false, true, 0x1B, 0), KeyDisposition::Pass);
    assert_eq!(client_key_disposition(false, false, 0x1B, 0), KeyDisposition::Pass);
    assert_eq!(client_key_disposition(false, true, 0x51, 0x51), KeyDisposition::SwallowRelease);
    assert_eq!(client_key_disposition(false, false, 0x51, 0x51), KeyDisposition::Swallow);
    assert_eq!(client_key_disposition(true, true, 0x51, 0x51), KeyDisposition::Pass);
    assert_eq!(client_key_disposition(true, false, 0x41, 0), KeyDisposition::Pass);
    assert_eq!(client_key_disposition(true, true, 0x1B, 0), KeyDisposition::Pass);
}

#[test]
fn away_force_release_is_ctrl_alt_p_only() {
    assert!(is_away_release_combo(0x50, true, true));
    assert!(!is_away_release_combo(0x50, true, false));
    assert!(!is_away_release_combo(0x50, false, true));
    assert!(!is_away_release_combo(0x50, false, false));
    assert!(!is_away_release_combo(0x41, true, true));
    assert!(!is_away_release_combo(0x1B, true, true));
}

#[test]
fn injected_mouse_and_keys_honor_both_il_flags() {
    assert!(!mouse_injected(0));
    assert!(mouse_injected(0x0000_0001));
    assert!(mouse_injected(0x0000_0002));
    assert!(mouse_injected(0x0000_0003));
    assert!(!mouse_injected(0x0000_0004));
    assert!(!key_injected(0));
    assert!(!key_injected(0x0000_0001)); // LLKHF_EXTENDED, not injected!
    assert!(key_injected(0x0000_0002));  // LLKHF_LOWER_IL_INJECTED
    assert!(key_injected(0x0000_0010));  // LLKHF_INJECTED
    assert!(key_injected(0x0000_0011));  // LLKHF_INJECTED | LLKHF_EXTENDED
    assert!(key_injected(0x0000_0012));
    assert!(!key_injected(0x0000_0004));
}

#[test]
fn xbutton_maps_back_and_forward() {
    assert_eq!(xbutton_button(1), Some(MouseButton::Back));
    assert_eq!(xbutton_button(2), Some(MouseButton::Forward));
    assert_eq!(xbutton_button(0), None);
    assert_eq!(xbutton_button(3), None);
}

#[test]
fn persistent_event_queue_preserves_and_drains_events() {
    clear_captured_events();
    push_captured_event(InputEvent::MouseDown {
        button: MouseButton::Left,
    });
    push_captured_event(InputEvent::MouseUp {
        button: MouseButton::Left,
    });
    let drained = drain_captured_events();
    assert_eq!(drained.len(), 2);
    assert!(drain_captured_events().is_empty());
}
