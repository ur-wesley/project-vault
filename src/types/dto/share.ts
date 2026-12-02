import { asString, isRecord } from "~/lib/guards";

/** Operating role of this device on the share link. */
export type ShareMode = "off" | "server" | "client";

/** Wizard role: the enabled mode, or `off` when disabled / mode off. */
export type ShareRole = "server" | "client" | "off";

/** Wizard role from the live status (`enabled` + `mode`).
    Disabled or `off`/unknown modes collapse to `"off"` so Step 1
    always has a single selection. Case- and whitespace-tolerant. */
export function shareRoleOf(
  mode: string | null | undefined,
  enabled: boolean | null | undefined,
): ShareRole {
  if (!enabled) return "off";
  const clean = (mode ?? "").trim().toLowerCase();
  if (clean === "server" || clean === "client") return clean;
  return "off";
}

/** True only when this device is the enabled server (controls peers). */
export function isShareServerActive(
  mode: string | null | undefined,
  enabled: boolean | null | undefined,
): boolean {
  return shareRoleOf(mode, enabled) === "server";
}

/** True only when this device is the enabled client (controlled). */
export function isShareClientActive(
  mode: string | null | undefined,
  enabled: boolean | null | undefined,
): boolean {
  return shareRoleOf(mode, enabled) === "client";
}

/** mDNS browse gate (reverse arch): only enabled clients dial/search for
    servers. Servers never browse — they listen/advertise and read the
    incoming polled-client list from status plus the paired (trusted) list.
    The paired list stays available on both sides. */
export function shareShouldBrowsePeers(
  mode: string | null | undefined,
  enabled: boolean | null | undefined,
): boolean {
  return isShareClientActive(mode, enabled);
}

export type ShareLayoutPosition = "left" | "right" | "above" | "below";

/** Backend status shape (camelCase) plus legacy connected-peer fields. */
export type ShareStatus = {
  enabled: boolean;
  mode: ShareMode;
  port: number;
  deviceName: string;
  peers: PeerInfo[];
  fingerprint: string;
  serverRunning: boolean;
  activePeer?: string | null;
  layout?: Record<string, string> | null;
  connectedPeerId?: string | null;
  connectedPeerName?: string | null;
  /** Controller id on the controlled side (client), camelCase + aliases. */
  controlledBy?: string | null;
  controlled_by?: string | null;
  controllerId?: string | null;
  controller_id?: string | null;
  /** Controlled peer id on the controller side (server), camelCase + aliases. */
  controlledPeerId?: string | null;
  controlled_peer_id?: string | null;
  /** Manual pause flag (pause hotkey / Pause button); camelCase + alias. */
  paused?: boolean | null;
  /** Edge-pin holder badge (issue 4): peer owning the cursor, or null while live. */
  holder?: string | null;
  /** Server ownership phase (`local`/`entering`/`away`/`leaving`). */
  ownership?: string | null;
  /** Last client poll arrival (ms); `0` = never. camelCase + snake alias. */
  lastPollMs?: number | null;
  last_poll_ms?: number | null;
  /** Queued frames waiting for the holder (outbox + unacked); `0` healthy. */
  queueDepth?: number | null;
  queue_depth?: number | null;
  /** Consecutive inject/motion failure streak; `0` healthy. */
  failCount?: number | null;
  fail_count?: number | null;
  /** True once the server saw the client's applied-ack for `Enter`. */
  appliedEnter?: boolean | null;
  applied_enter?: boolean | null;
};

/** Backend PeerInfo (camelCase) plus legacy `name`/`address`/`online` aliases. */
export type PeerInfo = {
  id: string;
  hostname: string;
  ip: string;
  port: number;
  fingerprint: string;
  role: string;
  /** Peer's live share mode (`server`/`client`/`""` unknown); wire name
      `peerMode` with `peer_mode`/`mode` aliases. `role` is NEVER a mode. */
  peerMode?: string | null;
  peer_mode?: string | null;
  mode?: string | null;
  /** All advertised dial candidates (host-first ranked). `ip` is the
      current dial target: the host-first best by default, or the
      user-picked candidate via `share_set_peer_address`. Older backends
      omit it — helpers fall back to `[ip]`. */
  addresses?: string[] | null;
  lastSeen?: number | null;
  discoveredAt?: number | null;
  online?: boolean | null;
  mouseEnabled: boolean;
  keyboardEnabled: boolean;
  clipboardEnabled: boolean;
  audioEnabled: boolean;
  layoutPosition?: ShareLayoutPosition | string | null;
  name?: string | null;
  address?: string | null;
  lastSeenMs?: number | null;
};

/** Backend TrustedPeer (camelCase) plus legacy `name`/`address` aliases. */
export type TrustedPeer = {
  id: string;
  fingerprint: string;
  hostname: string;
  ip: string;
  port: number;
  firstSeen?: number | null;
  lastSeenMs?: number | null;
  mouseEnabled: boolean;
  keyboardEnabled: boolean;
  clipboardEnabled: boolean;
  audioEnabled: boolean;
  layoutPosition?: ShareLayoutPosition | string | null;
  name?: string | null;
  address?: string | null;
  /** Local control role at pair time: `controller` / `controlled` / `""` (older peers). */
  roleAtPair?: string | null;
  role_at_pair?: string | null;
  /** Peer's last advertised live mode (`server`/`client`/`""` unknown). */
  peerMode?: string | null;
  peer_mode?: string | null;
  mode?: string | null;
  /** Known dial candidates (host-first). Empty for peers paired before
      this field; helpers fall back to `[ip]`. */
  addresses?: string[] | null;
};

/** Backend fullscreen gate plus legacy frontend values. */
export type ShareFullscreenMode = "gamesonly" | "any" | "pause" | "allow";

export type ShareSwitchMode = "edge" | "hotkey" | "both";

/** Backend ShareConditions (camelCase) with legacy fields kept. */
export type ShareConditions = {
  pauseOnFullscreen: boolean;
  fullscreenMode: ShareFullscreenMode;
  switchMode: ShareSwitchMode;
  blockedApps: string[];
  clipboardEnabled: boolean;
  lockHotkey?: string | null;
};

export type PeerLayout = {
  peerId: string;
  position: ShareLayoutPosition;
};

export type AudioMicMode = "always" | "pushtotalk";

/** Backend AudioConfig (camelCase) plus legacy frontend aliases. */
export type AudioConfig = {
  enabled: boolean;
  shareSystem: boolean;
  shareMic: boolean;
  micMode?: AudioMicMode | null;
  sampleRate?: number | null;
  bitrate?: number | null;
  micEnabled?: boolean | null;
  systemEnabled?: boolean | null;
  deviceId?: string | null;
  /** Client capture pre-gain, 0-100 (100 = unity). */
  inputGain?: number | null;
  input_gain?: number | null;
  /** Server playback level for incoming client audio, 0-100 (100 = unity). */
  outputVolume?: number | null;
  output_volume?: number | null;
  /** Server playback mute for incoming client audio. */
  muted?: boolean | null;
};

export type AudioDevice = {
  id: string;
  name: string;
  kind: "input" | "output";
};

/** Backend `share_get_audio_state` snapshot (camelCase). */
export type AudioStreamState = {
  streaming: boolean;
  receiving: boolean;
  queueFrames: number;
  lastError?: string | null;
  captureSource: string;
  /** Live server playback level, 0-100 (echoes the persisted config). */
  outputVolume?: number | null;
  output_volume?: number | null;
  /** Live server playback mute. */
  muted?: boolean | null;
  /** Live client capture pre-gain, 0-100. */
  inputGain?: number | null;
  input_gain?: number | null;
};

/** Backend `share_pairing_start` result (`session_id` arrives camelCase). */
export type PairingStart = {
  sessionId: string;
  codes: string[];
  session_id?: string | null;
};

/** Legacy pairing payload; prefer `PairingStart`. */
export type PairingCodes = {
  codes: string[];
  expiresAtMs?: number | null;
  sessionId?: string | null;
  session_id?: string | null;
};

/** Target for `share_pairing_start`: known peer id or direct dial. */
export type PairingTarget = { peerId: string } | { ip: string; port?: number };

/** Backend `share_push_clipboard` result (camelCase). */
export type ShareClipboardPayload = {
  kind: "text" | "image";
  text?: string | null;
  imageB64?: string | null;
  width?: number | null;
  height?: number | null;
  seq: number;
  originId: string;
};

/** Backend layout map: peer id -> screen edge. */
export type ShareLayoutMap = Record<string, string>;

/** Display hostname with `name` alias fallback for mixed payloads. */
export function peerDisplayName(peer: PeerInfo | TrustedPeer | unknown): string {
  if (!isRecord(peer)) return "";
  const hostname = asString(peer.hostname, "").trim();
  if (hostname.length > 0) return hostname;
  return asString(peer.name, "").trim();
}

/** Display ip with `address` alias fallback for mixed payloads. */
export function peerIp(peer: PeerInfo | TrustedPeer | unknown): string {
  if (!isRecord(peer)) return "";
  const ip = asString(peer.ip, "").trim();
  if (ip.length > 0) return ip;
  return asString(peer.address, "").trim();
}

/** True for loopback dial targets (`127.x`, `::1`, `localhost`). */
export function isLoopbackShareIp(raw: string): boolean {
  const ip = raw.trim().toLowerCase();
  if (ip === "::1" || ip === "localhost") return true;
  const v4 = ip.match(/^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/);
  if (v4) return v4[1] === "127";
  return false;
}

function shareIpRankParts(ip: string): [number, string] {
  const clean = ip.trim();
  if (isLoopbackShareIp(clean)) return [4, clean];
  const v4 = clean.match(/^(\d{1,3})\.(\d{1,3})\.(\d{1,3})\.(\d{1,3})$/);
  if (!v4) return [2, clean];
  const o = [Number(v4[1]), Number(v4[2]), Number(v4[3]), Number(v4[4])];
  if (o[0] === 169 && o[1] === 254) return [3, clean];
  if (o[0] === 10 || (o[0] === 192 && o[1] === 168) || (o[0] === 172 && o[1] >= 16 && o[1] <= 31))
    return [0, clean];
  if (o[0] === 100 && o[1] >= 64 && o[1] <= 127) return [1, clean];
  return [2, clean];
}

/** Dial rank for one IP string (lower wins): physical private LAN (0),
    Tailscale CGNAT (1), public/IPv6 (2), link-local (3), loopback (4).
    Mirrors the backend `rank_ipv4` so the picker sorts identically. */
export function shareIpRank(raw: string): number {
  return shareIpRankParts(raw)[0];
}

/** All known dial candidates for a peer (deduped, host-first ranked):
    `addresses` when present, else the single current `ip`. */
export function peerAddresses(peer: PeerInfo | TrustedPeer | unknown): string[] {
  if (!isRecord(peer)) return [];
  const raw: unknown = peer.addresses;
  const list = Array.isArray(raw)
    ? raw.filter((c): c is string => typeof c === "string").map((c) => c.trim()).filter((c) => c.length > 0)
    : [];
  const current = peerIp(peer);
  if (current.length > 0 && !list.includes(current)) list.push(current);
  const seen = new Set<string>();
  const out: string[] = [];
  for (const ip of list) {
    if (seen.has(ip)) continue;
    seen.add(ip);
    out.push(ip);
  }
  out.sort((a, b) => {
    const [ra, sa] = shareIpRankParts(a);
    const [rb, sb] = shareIpRankParts(b);
    if (ra !== rb) return ra - rb;
    if (sa === sb) return 0;
    return sa < sb ? -1 : 1;
  });
  return out;
}

/** Picker candidates: loopback hidden unless it is the only option
    (a loopback-only host still dials locally). */
export function peerDialCandidates(peer: PeerInfo | TrustedPeer | unknown): string[] {
  const all = peerAddresses(peer);
  if (all.length <= 1) return all;
  const dialable = all.filter((ip) => !isLoopbackShareIp(ip));
  return dialable.length > 0 ? dialable : all;
}

/** Last-seen timestamp with `lastSeenMs` alias fallback. */
export function peerLastSeen(peer: PeerInfo | TrustedPeer | unknown): number {
  if (!isRecord(peer)) return 0;
  const seen = peer.lastSeen;
  if (typeof seen === "number") return seen;
  const legacy = peer.lastSeenMs;
  if (typeof legacy === "number") return legacy;
  return 0;
}

/** Online-dot freshness window: lastSeen under 10s counts as online. */
export const SHARE_ONLINE_FRESHNESS_MS = 10_000;

/** Dedup key shared by the status/browse/trusted merge: id + fingerprint. */
export function sharePeerKey(peer: PeerInfo | TrustedPeer | unknown): string {
  if (!isRecord(peer)) return "";
  return `${asString(peer.id, "").trim()}::${asString(peer.fingerprint, "").trim()}`;
}

/** Merge peer lists with `share_get_status` first (source of truth),
    deduped by id+fingerprint so one device never renders twice. */
export function mergeSharePeers(
  ...lists: Array<Array<PeerInfo | TrustedPeer>>
): Array<PeerInfo | TrustedPeer> {
  const seen = new Set<string>();
  const out: Array<PeerInfo | TrustedPeer> = [];
  for (const list of lists) {
    for (const peer of list ?? []) {
      const key = sharePeerKey(peer);
      if (!key || seen.has(key)) continue;
      seen.add(key);
      out.push(peer);
    }
  }
  return out;
}

/** True when `lastSeenMs` is inside the online freshness window. */
export function isSharePeerOnline(
  lastSeenMs: number | null | undefined,
  nowMs: number = Date.now(),
): boolean {
  if (typeof lastSeenMs !== "number" || lastSeenMs <= 0) return false;
  return nowMs - lastSeenMs < SHARE_ONLINE_FRESHNESS_MS;
}

/** Short fingerprint for the Connected-now card (12 chars + ellipsis). */
export function shortFingerprint(fp: string | null | undefined): string {
  const clean = (fp ?? "").trim();
  if (!clean) return "";
  return clean.length > 12 ? `${clean.slice(0, 12)}…` : clean;
}

/** Live share mode a peer advertises (`server` / `client` / `""` unknown).
    Reads `peerMode` (wire) + `peer_mode` / `mode` aliases. `role`
    (`lan` / `manual` / `untrusted` / `peer`) is a discovery classifier and
    `roleAtPair` is OUR role at pair time — neither is ever a mode. */
export function peerShareMode(peer: PeerInfo | TrustedPeer | unknown): string {
  if (!isRecord(peer)) return "";
  for (const key of ["peerMode", "peer_mode", "mode"] as const) {
    const v = asString(peer[key], "").trim().toLowerCase();
    if (v === "server" || v === "client") return v;
  }
  return "";
}

/** Same-mode conflict for the settings warning: local `server` + a peer
    advertising `server` (or `client` + `client`) returns the local mode.
    Complementary or unknown modes return null — unknown never warns and
    never blocks pairing. */
export function shareModeMismatch(
  localMode: string | null | undefined,
  peers: Array<PeerInfo | TrustedPeer | unknown>,
): string | null {
  const local = (localMode ?? "").trim().toLowerCase();
  if (local !== "server" && local !== "client") return null;
  const clash = (peers ?? []).some((p) => peerShareMode(p) === local);
  return clash ? local : null;
}

/** Find the connected peer by id or fingerprint across merged lists. */
export function findSharePeer(
  id: string | null | undefined,
  ...lists: Array<Array<PeerInfo | TrustedPeer>>
): PeerInfo | TrustedPeer | null {
  const want = (id ?? "").trim();
  if (!want) return null;
  for (const list of lists) {
    for (const peer of list ?? []) {
      if (!isRecord(peer)) continue;
      if (asString(peer.id, "").trim() === want || asString(peer.fingerprint, "").trim() === want) {
        return peer;
      }
    }
  }
  return null;
}

/** Fallback card peer when `activePeer` resolves nowhere (mDNS miss):
    id + ip so the card never renders empty while connected. */
export function shareFallbackPeer(id: string, ip = ""): PeerInfo {
  const clean = id.trim();
  return {
    id: clean,
    hostname: clean,
    ip: ip.trim(),
    port: 0,
    fingerprint: "",
    role: "",
    lastSeen: 0,
    discoveredAt: 0,
    mouseEnabled: true,
    keyboardEnabled: true,
    clipboardEnabled: true,
    audioEnabled: true,
    layoutPosition: null,
  };
}

/** Edge-pin health helpers (issue 4) live in `./share-health` (keeps this
    module under the file budget); re-exported here so existing
    `~/types/dto/share` import sites keep working. */
export { shareHealthOf, shareHolderOf, type ShareHealth } from "./share-health";

/** Session id with `session_id` alias fallback for mixed payloads. */
export function pairingSessionIdOf(value: PairingStart | unknown): string {
  if (!isRecord(value)) return "";
  const camel = asString(value.sessionId, "").trim();
  if (camel.length > 0) return camel;
  return asString(value.session_id, "").trim();
}

/** Code pills with shape guard for mixed payloads. */
export function pairingCodesOf(value: PairingStart | PairingCodes | unknown): string[] {
  if (!isRecord(value)) return [];
  const codes: unknown = value.codes;
  if (Array.isArray(codes)) return codes.filter((c): c is string => typeof c === "string");
  return [];
}

/** Clamp a 0-100 gain to range (finite numbers only, else the fallback). */
export function clampShareGain(raw: unknown, fallback: number): number {
  if (typeof raw !== "number" || !Number.isFinite(raw)) return fallback;
  if (raw <= 0) return 0;
  if (raw >= 100) return 100;
  return Math.round(raw);
}

/** Server playback level from a mixed-shape AudioConfig (camelCase + snake). */
export function audioOutputVolumeOf(config: AudioConfig | unknown): number {
  if (!isRecord(config)) return 100;
  return clampShareGain(config.outputVolume ?? config.output_volume, 100);
}

/** Server playback mute from a mixed-shape AudioConfig. */
export function audioMutedOf(config: AudioConfig | unknown): boolean {
  if (!isRecord(config)) return false;
  return config.muted === true;
}

/** Client capture pre-gain from a mixed-shape AudioConfig. */
export function audioInputGainOf(config: AudioConfig | unknown): number {
  if (!isRecord(config)) return 100;
  return clampShareGain(config.inputGain ?? config.input_gain, 100);
}

/** Streaming snapshot with shape guard for mixed payloads. */
export function audioStreamStateOf(value: AudioStreamState | unknown): AudioStreamState | null {
  if (!isRecord(value)) return null;
  if (typeof value.streaming !== "boolean" || typeof value.receiving !== "boolean") return null;
  const queueFrames = typeof value.queueFrames === "number" ? value.queueFrames : 0;
  const num = (v: unknown, fallback: number) =>
    typeof v === "number" && Number.isFinite(v) ? v : fallback;
  return {
    streaming: value.streaming,
    receiving: value.receiving,
    queueFrames,
    lastError: asString(value.lastError, ""),
    captureSource: asString(value.captureSource, ""),
    outputVolume: num(value.outputVolume ?? value.output_volume, 100),
    muted: typeof value.muted === "boolean" ? value.muted : false,
    inputGain: num(value.inputGain ?? value.input_gain, 100),
  };
}

/** Audio device list with shape guard for mixed payloads. */
export function audioDevicesOf(value: AudioDevice[] | unknown): AudioDevice[] {
  if (!Array.isArray(value)) return [];
  const out: AudioDevice[] = [];
  for (const item of value) {
    if (!isRecord(item)) continue;
    const id = asString(item.id, "").trim();
    const name = asString(item.name, "").trim();
    if (!id || !name) continue;
    const kindRaw = asString(item.kind, "").trim().toLowerCase();
    out.push({ id, name, kind: kindRaw === "output" ? "output" : "input" });
  }
  return out;
}

/** Active window for the blocked-apps picker (subset of `WindowInfoDto`). */
export type ShareWindow = {
  id: number;
  title: string;
  appName: string;
};

/** Active-window list with shape guard; drops empty-title entries
    (minimized/untitled windows carry no usable block text). */
export function shareWindowsOf(value: unknown): ShareWindow[] {
  if (!Array.isArray(value)) return [];
  const out: ShareWindow[] = [];
  for (const item of value) {
    if (!isRecord(item)) continue;
    const title = asString(item.title, "").trim();
    if (!title) continue;
    out.push({
      id: typeof item.id === "number" ? item.id : 0,
      title,
      appName: asString(item.appName, "").trim(),
    });
  }
  return out;
}

/** Stored `blocked_apps` entry for a picked window: app name wins (covers
    renamed windows), else the full title. Stored shape stays `string[]`. */
export function windowBlockEntry(window: ShareWindow): string {
  const app = window.appName.trim();
  if (app.length > 0) return app;
  return window.title.trim();
}

/** Picker label: `title — appName`, or the bare title when unknown. */
export function windowDisplayName(window: ShareWindow): string {
  const app = window.appName.trim();
  if (app.length > 0) return `${window.title} — ${app}`;
  return window.title;
}

/** Case-insensitive search across title + app name for the picker. */
export function filterShareWindows(windows: ShareWindow[], query: string): ShareWindow[] {
  const q = query.trim().toLowerCase();
  if (!q) return windows;
  return windows.filter((w) => `${w.title} ${w.appName}`.toLowerCase().includes(q));
}
