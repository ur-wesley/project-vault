import { asString, isRecord } from "~/lib/guards";

export type AudioMicMode = "always" | "pushtotalk";

/** Backend AudioConfig (camelCase) plus legacy frontend aliases. */
export type AudioConfig = {
  enabled: boolean;
  shareSystem: boolean;
  shareMic: boolean;
  micMode?: AudioMicMode | null;
  sampleRate?: number | null;
  channels?: number | null;
  bitrate?: number | null;
  micEnabled?: boolean | null;
  systemEnabled?: boolean | null;
  deviceId?: string | null;
  systemDeviceId?: string | null;
  micDeviceId?: string | null;
  outputDeviceId?: string | null;
  /** Capture pre-gain, 0-100 (100 = unity). */
  inputGain?: number | null;
  input_gain?: number | null;
  /** Playback level for incoming peer audio, 0-100 (100 = unity). */
  outputVolume?: number | null;
  output_volume?: number | null;
  /** Playback mute for incoming peer audio. */
  muted?: boolean | null;
  /** Allow bidirectional audio (Server -> Client as well as Client -> Server). */
  bidirectional?: boolean | null;
  /** Automatically start streaming audio when a peer channel connects. */
  autoStart?: boolean | null;
  /** Optional Push-to-Talk key label. */
  pttHotkey?: string | null;
  /** Mute local speakers while streaming system audio (Server-only playback). */
  muteLocalOutput?: boolean | null;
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
  /** Live playback level, 0-100 (echoes the persisted config). */
  outputVolume?: number | null;
  output_volume?: number | null;
  /** Live playback mute. */
  muted?: boolean | null;
  /** Live capture pre-gain, 0-100. */
  inputGain?: number | null;
  input_gain?: number | null;
  /** Live outgoing RMS signal level (0-100). */
  txLevel?: number | null;
  tx_level?: number | null;
  /** Live incoming RMS signal level (0-100). */
  rxLevel?: number | null;
  rx_level?: number | null;
  /** Active OS capture device label. */
  activeCaptureDevice?: string | null;
  active_capture_device?: string | null;
  /** Active OS output device label. */
  activeOutputDevice?: string | null;
  active_output_device?: string | null;
};

export const DEFAULT_AUDIO_CONFIG: AudioConfig = {
  enabled: false,
  shareSystem: false,
  shareMic: false,
  micMode: "always",
  sampleRate: 48000,
  channels: 2,
  bitrate: 96000,
  deviceId: null,
  systemDeviceId: null,
  micDeviceId: null,
  outputDeviceId: null,
  inputGain: 100,
  outputVolume: 100,
  muted: false,
  bidirectional: false,
  autoStart: false,
  pttHotkey: "",
  muteLocalOutput: true,
};

/** Clamp a 0-100 gain to range (finite numbers only, else the fallback). */
export function clampShareGain(raw: unknown, fallback: number): number {
  if (typeof raw !== "number" || !Number.isFinite(raw)) return fallback;
  if (raw <= 0) return 0;
  if (raw >= 100) return 100;
  return Math.round(raw);
}

/** Normalize an AudioConfig payload preserving all stereo/device/bidirectional fields. */
export function normalizeAudioConfig(c: Partial<AudioConfig> | null | undefined): AudioConfig {
  const src = c ?? {};
  const channels = src.channels === 1 ? 1 : 2;
  const bitrateRaw = typeof src.bitrate === "number" && Number.isFinite(src.bitrate) ? src.bitrate : 96000;
  const bitrate = Math.min(192000, Math.max(8000, Math.round(bitrateRaw)));
  return {
    enabled: Boolean(src.enabled),
    shareSystem: Boolean(src.shareSystem ?? src.systemEnabled ?? false),
    shareMic: Boolean(src.shareMic ?? src.micEnabled ?? false),
    micMode: src.micMode === "pushtotalk" ? "pushtotalk" : "always",
    sampleRate: src.sampleRate ?? 48000,
    channels,
    bitrate,
    deviceId: src.deviceId ?? null,
    systemDeviceId: src.systemDeviceId ?? null,
    micDeviceId: src.micDeviceId ?? src.deviceId ?? null,
    outputDeviceId: src.outputDeviceId ?? null,
    inputGain: audioInputGainOf(src),
    outputVolume: audioOutputVolumeOf(src),
    muted: audioMutedOf(src),
    bidirectional: Boolean(src.bidirectional),
    autoStart: Boolean(src.autoStart),
    pttHotkey: typeof src.pttHotkey === "string" ? src.pttHotkey : "",
    muteLocalOutput: src.muteLocalOutput !== false,
  };
}

/** Playback level from a mixed-shape AudioConfig (camelCase + snake). */
export function audioOutputVolumeOf(config: AudioConfig | unknown): number {
  if (!isRecord(config)) return 100;
  return clampShareGain(config.outputVolume ?? config.output_volume, 100);
}

/** Playback mute from a mixed-shape AudioConfig. */
export function audioMutedOf(config: AudioConfig | unknown): boolean {
  if (!isRecord(config)) return false;
  return config.muted === true;
}

/** Capture pre-gain from a mixed-shape AudioConfig. */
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
    txLevel: clampShareGain(value.txLevel ?? value.tx_level, 0),
    rxLevel: clampShareGain(value.rxLevel ?? value.rx_level, 0),
    activeCaptureDevice: asString(value.activeCaptureDevice ?? value.active_capture_device, ""),
    activeOutputDevice: asString(value.activeOutputDevice ?? value.active_output_device, ""),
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
