import type {
  AudioConfig,
  AudioDevice,
  AudioStreamState,
  PairingStart,
  PairingTarget,
  PeerInfo,
  ShareClipboardPayload,
  ShareConditions,
  ShareLayoutMap,
  ShareLayoutPosition,
  ShareMode,
  SharePermissions,
  ShareStatus,
  TrustedPeer,
  WindowInfoDto,
} from "~/types/dto";
import { tauriInvoke } from "./utils";

export function shareGetStatus() {
  return tauriInvoke<ShareStatus>("share_get_status");
}

export function shareSetEnabled(enabled: boolean) {
  return tauriInvoke<ShareStatus>("share_set_enabled", { enabled });
}

export function shareSetMode(mode: ShareMode) {
  return tauriInvoke<ShareStatus>("share_set_mode", { mode });
}

export function shareSetDeviceName(deviceName: string) {
  return tauriInvoke<ShareStatus>("share_set_device_name", { deviceName });
}

export function shareSetPort(port: number) {
  return tauriInvoke<ShareStatus>("share_set_port", { port });
}

export function shareGetPermissions() {
  return tauriInvoke<SharePermissions>("share_get_permissions");
}

export function shareGetFingerprint() {
  return tauriInvoke<string>("share_get_fingerprint");
}

export function shareDiscoverPeers(timeoutSecs?: number) {
  return tauriInvoke<PeerInfo[]>("share_discover_peers", {
    timeoutSecs: timeoutSecs ?? null,
  });
}

export function shareAddManualPeer(address: string, port?: number) {
  return tauriInvoke<PeerInfo>("share_add_manual_peer", {
    address,
    port: port ?? null,
  });
}

export function sharePairingStart(target: PairingTarget) {
  if ("peerId" in target) {
    return tauriInvoke<PairingStart>("share_pairing_start", { peerId: target.peerId });
  }
  return tauriInvoke<PairingStart>("share_pairing_start", {
    ip: target.ip,
    port: target.port ?? null,
  });
}

export function sharePairingCodes(sessionId?: string) {
  return tauriInvoke<string[]>("share_pairing_codes", sessionId ? { sessionId } : {});
}

export type PairingStatus = {
  phase: "idle" | "pick_3" | "show_single" | "show_codes" | "waiting_pick" | "verifying" | string;
  message: string;
  sessionId: string | null;
  session_id?: string | null;
  codes: string[];
  role: string;
};

export function sharePairingStatus(sessionId?: string) {
  return tauriInvoke<PairingStatus>("share_pairing_status", sessionId ? { sessionId } : {});
}

export function sharePairingPick(input: { sessionId?: string; code: string }) {
  // Normalize like the backend (`norm_code`): 6 digits, no dashes/spaces,
  // so `XXX-XXX` pills and pasted variants compare identically.
  const code = input.code.replace(/\D/g, "");
  return tauriInvoke<boolean>("share_pairing_pick", {
    sessionId: input.sessionId ?? null,
    code,
  });
}

export function sharePairingCancel(sessionId?: string) {
  return tauriInvoke<void>("share_pairing_cancel", sessionId ? { sessionId } : {});
}

export function shareListTrusted() {
  return tauriInvoke<TrustedPeer[]>("share_list_trusted");
}

export function shareUnpair(peerId: string) {
  return tauriInvoke<TrustedPeer[]>("share_unpair", { peerId });
}

export function shareGetConditions() {
  return tauriInvoke<ShareConditions>("share_get_conditions");
}

export function shareSetConditions(conditions: ShareConditions) {
  return tauriInvoke<ShareConditions>("share_set_conditions", {
    conditions,
  });
}

export function shareSetLayout(input: { peerId: string; position: ShareLayoutPosition }) {
  return tauriInvoke<ShareLayoutMap>("share_set_layout", {
    peerId: input.peerId,
    position: input.position,
  });
}

export function shareSetPeerFlags(peerId: string, flags: Partial<Pick<TrustedPeer, "mouseEnabled" | "keyboardEnabled" | "clipboardEnabled" | "audioEnabled">>) {
  return tauriInvoke<TrustedPeer>("share_set_peer_flags", { peerId, flags });
}

/** Pick the dial IP for a known peer from its advertised candidates.
    The backend keeps the choice across re-browse while still advertised;
    the live port always wins. Returns the refreshed status. */
export function shareSetPeerAddress(peerId: string, ip: string) {
  return tauriInvoke<ShareStatus>("share_set_peer_address", { peerId, ip });
}

export function shareGetAudioConfig() {
  return tauriInvoke<AudioConfig>("share_get_audio_config");
}

export function shareSetAudioConfig(config: AudioConfig) {
  return tauriInvoke<AudioConfig>("share_set_audio_config", { config });
}

export function shareListAudioDevices() {
  return tauriInvoke<AudioDevice[]>("share_list_audio_devices");
}

export function shareGetAudioState() {
  return tauriInvoke<AudioStreamState>("share_get_audio_state");
}

export function sharePushAudioBatch(peerId: string | undefined, packets: string[]) {
  return tauriInvoke<number>("share_push_audio_batch", {
    peerId: peerId ?? null,
    packets,
  });
}

export function shareStartAudioStream(peerId?: string) {
  return tauriInvoke<AudioStreamState>("share_start_audio_stream", {
    peerId: peerId ?? null,
  });
}

export function shareStopAudioStream() {
  return tauriInvoke<AudioStreamState>("share_stop_audio_stream");
}

export function shareTestAudioOutput() {
  return tauriInvoke<void>("share_test_audio_output");
}

export function sharePushClipboard(input?: { text?: string; peerId?: string }) {
  return tauriInvoke<ShareClipboardPayload>("share_push_clipboard", {
    text: input?.text ?? null,
    peerId: input?.peerId ?? null,
  });
}

export function shareSetActivePeer(peerId?: string | null) {
  return tauriInvoke<ShareStatus>("share_set_active_peer", {
    peerId: peerId ?? null,
  });
}

export function shareForwardTest(peerId?: string) {
  return tauriInvoke<string>("share_forward_test", peerId ? { peerId } : {});
}

/** Controlled-client release: dials `Leave` to the controller (Esc path). */
export function shareReleaseControl() {
  return tauriInvoke<ShareStatus>("share_release_control");
}

/** Flip the manual share pause flag (pause hotkey / Pause button). */
export function shareTogglePause() {
  return tauriInvoke<ShareStatus>("share_toggle_pause");
}

/** Set the manual share pause flag explicitly. */
export function shareSetPaused(paused: boolean) {
  return tauriInvoke<ShareStatus>("share_set_paused", { paused });
}

export function shareSendInput(input: { event: unknown; peerId?: string; force?: boolean }) {
  return tauriInvoke<void>("share_send_input", {
    event: input.event,
    peerId: input.peerId ?? null,
    force: input.force ?? null,
  });
}

/**
 * Active windows for the blocked-apps picker. Reuses the screenshot
 * `list_windows` command (xcap id/title/app_name, minimized/empty already
 * filtered backend-side). Fetched on demand only — never polled.
 */
export function shareListWindows() {
  return tauriInvoke<WindowInfoDto[]>("list_windows");
}
