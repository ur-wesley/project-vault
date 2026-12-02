import { createEffect, createSignal, onCleanup } from "solid-js";
import { createQuery, useQueryClient } from "@tanstack/solid-query";
import { toast } from "solid-sonner";
import type { ResultAsync } from "neverthrow";
import type { StableError } from "~/types/error";
import type {
  AudioConfig,
  AudioDevice,
  AudioStreamState,
  PairingStart,
  PairingTarget,
  PeerInfo,
  ShareConditions,
  ShareLayoutPosition,
  ShareMode,
  ShareStatus,
  ShareWindow,
  TrustedPeer,
} from "~/types/dto";
import {
  DEFAULT_AUDIO_CONFIG,
  DEFAULT_SHARE_CONDITIONS,
  DEFAULT_SHARE_PERMISSIONS,
  audioDevicesOf,
  audioStreamStateOf,
  normalizeAudioConfig,
  pairingCodesOf,
  pairingSessionIdOf,
  shareShouldBrowsePeers,
  shareWindowsOf,
} from "~/types/dto/share";
import { queryKeys } from "~/services/query-keys";
import {
  shareAddManualPeer,
  shareDiscoverPeers,
  shareForwardTest,
  shareGetAudioConfig,
  shareGetAudioState,
  shareGetConditions,
  shareGetPermissions,
  shareGetStatus,
  shareListAudioDevices,
  shareListTrusted,
  shareListWindows,
  sharePairingCancel,
  sharePairingCodes,
  sharePairingPick,
  sharePairingStart,
  sharePairingStatus,
  shareReleaseControl,
  shareSendInput,
  shareSetActivePeer,
  shareSetAudioConfig,
  shareSetConditions,
  shareSetDeviceName,
  shareSetEnabled,
  shareSetLayout,
  shareSetMode,
  shareSetPeerAddress,
  shareSetPeerFlags,
  shareSetPort,
  shareStartAudioStream,
  shareStopAudioStream,
  shareTestAudioOutput,
  shareTogglePause,
  shareUnpair,
} from "~/services/tauri/share";
import { stableErrorMessage } from "~/lib/invoke-error";

export type ShareT = (key: string, args?: Record<string, unknown>) => string;

async function unwrap<T>(t: ShareT, p: ResultAsync<T, StableError>, fallback: T): Promise<T> {
  const r = await p;
  if (r.isErr()) {
    toast.error(stableErrorMessage(t as never, r.error));
    return fallback;
  }
  return r.value;
}

export function useShareModel(t: ShareT) {
  const qc = useQueryClient();
  const [busy, setBusy] = createSignal(false);
  const [manualIp, setManualIp] = createSignal("");
  const [deviceName, setDeviceName] = createSignal("");
  const [portInput, setPortInput] = createSignal("24800");
  const [pairingOpen, setPairingOpen] = createSignal(false);
  const [pairingCodes, setPairingCodes] = createSignal<PairingStart | null>(null);
  const [pairingSessionId, setPairingSessionId] = createSignal<string | null>(null);
  const [pairingPhase, setPairingPhase] = createSignal("connecting");
  const [pairingStatus, setPairingStatus] = createSignal("");
  /** Backend pairing role: `initiator` = PICKER (tap 1-of-3),
      `responder` = SHOWER (display 1 code). Drives the dialog mode. */
  const [pairingRole, setPairingRole] = createSignal("");

  // While the dialog is open, poll `share_pairing_status` for progress
  // (verifying / expired) and code refresh.
  createEffect(() => {
    if (!pairingOpen()) return;
    const id = pairingSessionId() ?? undefined;
    const timer = setInterval(() => {
      void (async () => {
        const r = await sharePairingStatus(id);
        if (r.isErr()) return;
        const s = r.value;
        if (s.phase === "idle") {
          setPairingOpen(false);
          setPairingCodes(null);
          setPairingSessionId(null);
          setPairingRole("");
          return;
        }
        setPairingPhase(s.phase);
        setPairingStatus(s.message);
        if (s.role) setPairingRole(s.role);
        if (s.codes.length > 0) {
          const current = pairingCodes();
          if (current) setPairingCodes({ ...current, codes: s.codes });
        }
      })();
    }, 1000);
    onCleanup(() => clearInterval(timer));
  });

  // Inbound (responder) sessions are watched by the global
  // `SharePairingHost` mounted in `App`, so the shower dialog auto-opens
  // even when Settings is closed. Single-Connect: only the initiator
  // clicks Connect; the dialed device never needs its own start
  // (`run_initiator` dials `pair-ca` and the responder registers the
  // session on accept).

  const statusQ = createQuery(() => ({
    queryKey: [...queryKeys.shareStatus] as const,
    queryFn: () => unwrap(t, shareGetStatus(), null as unknown as ShareStatus),
    // Live edge-pin health (issue 4): the holder/queue/ack block must feel
    // live while pinned, not 5 s stale.
    refetchInterval: 2000,
  }));

  // Reverse arch: only enabled clients browse/dial servers. Servers never
  // browse — they listen/advertise; incoming clients arrive via status
  // polling + the paired (trusted) list, which stays enabled both sides.
  const peersQ = createQuery(() => ({
    queryKey: [...queryKeys.sharePeers] as const,
    queryFn: () => unwrap(t, shareDiscoverPeers(), [] as PeerInfo[]),
    enabled: shareShouldBrowsePeers(statusQ.data?.mode, statusQ.data?.enabled ?? false),
  }));

  const trustedQ = createQuery(() => ({
    queryKey: [...queryKeys.shareTrusted] as const,
    queryFn: () => unwrap(t, shareListTrusted(), [] as TrustedPeer[]),
    enabled: (statusQ.data?.enabled ?? false) === true,
    // Freshness for the Connected-now card: re-pin the list while sharing.
    refetchInterval: 4000,
  }));

  const conditionsQ = createQuery(() => ({
    queryKey: [...queryKeys.shareConditions] as const,
    queryFn: () => unwrap(t, shareGetConditions(), DEFAULT_SHARE_CONDITIONS),
  }));

  const audioQ = createQuery(() => ({
    queryKey: ["share", "audio-config"] as const,
    queryFn: () => unwrap(t, shareGetAudioConfig(), DEFAULT_AUDIO_CONFIG),
  }));

  const permissionsQ = createQuery(() => ({
    queryKey: [...queryKeys.sharePermissions] as const,
    queryFn: () => unwrap(t, shareGetPermissions(), DEFAULT_SHARE_PERMISSIONS),
  }));

  const audioDevicesQ = createQuery(() => ({
    queryKey: [...queryKeys.shareAudioDevices] as const,
    queryFn: async () => {
      const r = await shareListAudioDevices();
      if (r.isErr()) {
        toast.error(stableErrorMessage(t as never, r.error));
        return [] as AudioDevice[];
      }
      return audioDevicesOf(r.value);
    },
  }));

  const audioStateQ = createQuery(() => ({
    queryKey: [...queryKeys.shareAudioState] as const,
    queryFn: async () => {
      const r = await shareGetAudioState();
      if (r.isErr()) return null as AudioStreamState | null;
      return audioStreamStateOf(r.value);
    },
    refetchInterval: () => (audioQ.data?.enabled ? 750 : 2500),
  }));

  // Active windows for the blocked-apps picker. On demand only (mount +
  // refresh button in ShareSettingsTab): no `enabled` gate and no
  // `refetchInterval`, so this never polls.
  const windowsQ = createQuery(() => ({
    queryKey: [...queryKeys.shareWindows] as const,
    queryFn: async () => {
      const r = await shareListWindows();
      if (r.isErr()) {
        toast.error(stableErrorMessage(t as never, r.error));
        return [] as ShareWindow[];
      }
      return shareWindowsOf(r.value);
    },
    enabled: false,
  }));

  async function refresh(...keys: readonly (readonly string[])[]) {
    for (const k of keys) await qc.invalidateQueries({ queryKey: k });
  }

  const onToggleEnabled = async (checked: boolean) => {
    setBusy(true);
    try {
      const r = await shareSetEnabled(checked);
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else await refresh(queryKeys.shareStatus);
    } finally {
      setBusy(false);
    }
  };

  const onSetMode = async (mode: ShareMode) => {
    setBusy(true);
    try {
      const r = await shareSetMode(mode);
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else await refresh(queryKeys.shareStatus);
    } finally {
      setBusy(false);
    }
  };

  /** Role-first wizard pick: `off` disables via `share_set_mode("off")`;
      `server`/`client` sets the mode then ensures enabled. Pairing
      (trusted list) is preserved by the backend — only the live
      control hold (`active_peer`/`controlled_by`) is cleared. */
  const onPickRole = async (role: ShareMode) => {
    setBusy(true);
    try {
      const modeR = await shareSetMode(role);
      if (modeR.isErr()) {
        toast.error(stableErrorMessage(t as never, modeR.error));
        return;
      }
      if (role === "server" || role === "client") {
        const enabledNow = modeR.value.enabled;
        if (!enabledNow) {
          const enR = await shareSetEnabled(true);
          if (enR.isErr()) toast.error(stableErrorMessage(t as never, enR.error));
        }
      }
      await refresh(queryKeys.shareStatus);
    } finally {
      setBusy(false);
    }
  };

  const onSaveDeviceName = async () => {
    const name = deviceName().trim();
    if (!name) return;
    setBusy(true);
    try {
      const r = await shareSetDeviceName(name);
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else {
        toast.success(t("settings.shareDeviceSaved"));
        await refresh(queryKeys.shareStatus);
      }
    } finally {
      setBusy(false);
    }
  };

  const onDiscover = async () => {
    setBusy(true);
    try {
      await refresh(queryKeys.sharePeers);
    } finally {
      setBusy(false);
    }
  };

  const onAddManual = async () => {
    const raw = manualIp().trim();
    if (!raw) return;
    // Accept `ip` or `ip:port` (no colon in the host part, so IPv6
    // literals never split; the peer shows its automatic port in the
    // status card / discovery list); without a port the backend default
    // (24800, back-compat) applies.
    const m = raw.match(/^([^:]+):(\d{1,5})$/);
    const address = (m ? m[1] : raw).trim();
    const port = m ? Number.parseInt(m[2] ?? "", 10) : undefined;
    if (!address) return;
    setBusy(true);
    try {
      const r = await shareAddManualPeer(
        address,
        Number.isInteger(port) && (port as number) > 0 && (port as number) <= 65535 ? (port as number) : undefined,
      );
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else {
        setManualIp("");
        toast.success(t("settings.sharePeerAdded"));
        await refresh(queryKeys.sharePeers);
      }
    } finally {
      setBusy(false);
    }
  };

  const onStartPairing = async (target: PairingTarget) => {
    setBusy(true);
    // Open the dialog immediately so the user sees "Connecting…" instead
    // of a dead button while the TLS + SAS handshake runs.
    setPairingCodes({ sessionId: "", codes: [] });
    setPairingPhase("connecting");
    setPairingStatus(t("settings.sharePairingConnecting"));
    setPairingOpen(true);
    try {
      const r = await sharePairingStart(target);
      if (r.isErr()) {
        toast.error(stableErrorMessage(t as never, r.error));
        setPairingOpen(false);
        setPairingCodes(null);
        setPairingSessionId(null);
        setPairingRole("");
      } else {
        const started: PairingStart = {
          sessionId: pairingSessionIdOf(r.value),
          codes: pairingCodesOf(r.value),
        };
        setPairingSessionId(started.sessionId);
        setPairingCodes(started);
        // We dialed, so we are the PICKER (tap 1-of-3).
        setPairingRole("initiator");
        setPairingPhase("pick_3");
        setPairingStatus(t("settings.sharePairingPickCode"));
      }
    } finally {
      setBusy(false);
    }
  };

  const onPickCode = async (code: string) => {
    setBusy(true);
    setPairingPhase("verifying");
    setPairingStatus(t("settings.sharePairingVerifying"));
    try {
      const sessionId = pairingSessionId() ?? undefined;
      const r = await sharePairingPick({ sessionId, code });
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else if (r.value === true) {
        setPairingOpen(false);
        setPairingCodes(null);
        setPairingSessionId(null);
        setPairingRole("");
        toast.success(t("settings.sharePaired"));
        await refresh(queryKeys.shareTrusted, queryKeys.shareStatus);
      } else {
        toast.error(t("settings.sharePairingMismatch"));
        const codes = await sharePairingCodes(sessionId);
        if (codes.isOk()) {
          const current = pairingCodes();
          if (current) setPairingCodes({ ...current, codes: codes.value });
        }
      }
    } finally {
      setBusy(false);
    }
  };

  const onCancelPairing = async () => {
    const r = await sharePairingCancel(pairingSessionId() ?? undefined);
    if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
    setPairingOpen(false);
    setPairingCodes(null);
    setPairingSessionId(null);
    setPairingRole("");
  };

  const onUnpair = async (peerId: string) => {
    setBusy(true);
    try {
      const r = await shareUnpair(peerId);
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else await refresh(queryKeys.shareTrusted, queryKeys.shareStatus);
    } finally {
      setBusy(false);
    }
  };

  const onSaveConditions = async (c: ShareConditions) => {
    setBusy(true);
    try {
      const r = await shareSetConditions(c);
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else {
        toast.success(t("settings.saved"));
        await refresh(queryKeys.shareConditions);
      }
    } finally {
      setBusy(false);
    }
  };

  const onSetLayout = async (peerId: string, position: ShareLayoutPosition) => {
    const r = await shareSetLayout({ peerId, position });
    if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
    else await refresh(queryKeys.shareTrusted, queryKeys.shareStatus);
  };

  const onSetPeerFlags = async (
    peerId: string,
    flags: Partial<Pick<TrustedPeer, "mouseEnabled" | "keyboardEnabled" | "clipboardEnabled" | "audioEnabled">>,
  ) => {
    const r = await shareSetPeerFlags(peerId, flags);
    if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
    else await refresh(queryKeys.shareTrusted);
  };

  /** Pick the dial IP for a peer from its advertised candidates
      (`ip:port` picker). The backend keeps the choice while advertised. */
  const onSetPeerAddress = async (peerId: string, ip: string) => {
    const clean = ip.trim();
    if (!clean) return;
    setBusy(true);
    try {
      const r = await shareSetPeerAddress(peerId, clean);
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else await refresh(queryKeys.shareStatus, queryKeys.shareTrusted, queryKeys.sharePeers);
    } finally {
      setBusy(false);
    }
  };

  const onControlPeer = async (peerId: string) => {
    setBusy(true);
    try {
      const r = await shareSetActivePeer(peerId);
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else {
        // Client-dialed: the server queued a control request — the client
        // picks it up on its next poll (server never dials out).
        toast.success(`Control requested for ${peerId} — the client picks it up on its next poll`);
        // Enter transition: refresh every list so the card pins instantly.
        await refresh(queryKeys.shareStatus, queryKeys.shareTrusted, queryKeys.sharePeers);
      }
    } finally {
      setBusy(false);
    }
  };

  const onReleaseControl = async () => {
    setBusy(true);
    try {
      // Client-side Esc release dials Leave via share_release_control;
      // servers use share_set_active_peer(null).
      const r =
        statusQ.data?.mode === "client"
          ? await shareReleaseControl()
          : await shareSetActivePeer(null);
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      // Leave transition: drop the card everywhere without stale entries.
      else await refresh(queryKeys.shareStatus, queryKeys.shareTrusted, queryKeys.sharePeers);
    } finally {
      setBusy(false);
    }
  };

  /** Flip the manual pause flag (pause hotkey / Pause button). */
  const onTogglePause = async () => {
    setBusy(true);
    try {
      const r = await shareTogglePause();
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else await refresh(queryKeys.shareStatus);
    } finally {
      setBusy(false);
    }
  };

  const onForwardTest = async (peerId: string) => {
    setBusy(true);
    try {
      // Manual smoke test: queued Enter + MouseRel(40,0) + A tap for the
      // client to pull — stays in control. Client-dialed, server never dials.
      const r = await shareForwardTest(peerId);
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else {
        toast.success(r.value);
        await refresh(queryKeys.shareStatus);
      }
    } finally {
      setBusy(false);
    }
  };

  const onNudgeMouse = async (peerId: string) => {
    const r = await shareSendInput({ event: { type: "mouseRel", dx: 20, dy: 0 }, peerId, force: true });
    if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
    else await refresh(queryKeys.shareStatus);
  };

  /** True only when this device is the enabled server: the only role that controls peers. */
  const isServer = () => statusQ.data?.mode === "server" && (statusQ.data?.enabled ?? false);

  const onSaveAudio = async (c: AudioConfig) => {
    setBusy(true);
    try {
      const normalized = normalizeAudioConfig(c);
      const r = await shareSetAudioConfig(normalized);
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else {
        toast.success(t("settings.saved"));
        await refresh(["share", "audio-config"]);
      }
    } finally {
      setBusy(false);
    }
  };

  const onSetPort = async () => {
    const parsed = Number.parseInt(portInput().trim(), 10);
    if (!Number.isInteger(parsed) || parsed <= 0 || parsed > 65535) return;
    setBusy(true);
    try {
      const r = await shareSetPort(parsed);
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else {
        toast.success(t("settings.sharePortSaved"));
        await refresh(queryKeys.shareStatus, queryKeys.shareConditions);
      }
    } finally {
      setBusy(false);
    }
  };

  const onStartAudioStream = async (peerId?: string) => {
    setBusy(true);
    try {
      const r = await shareStartAudioStream(peerId);
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else await refresh(queryKeys.shareAudioState);
    } finally {
      setBusy(false);
    }
  };

  const onStopAudioStream = async () => {
    setBusy(true);
    try {
      const r = await shareStopAudioStream();
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else await refresh(queryKeys.shareAudioState);
    } finally {
      setBusy(false);
    }
  };

  const onTestAudioOutput = async () => {
    setBusy(true);
    try {
      const r = await shareTestAudioOutput();
      if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
      else await refresh(queryKeys.shareAudioState);
    } finally {
      setBusy(false);
    }
  };

  return {
    busy, manualIp, setManualIp, deviceName, setDeviceName, portInput, setPortInput,
    pairingOpen, pairingCodes, pairingSessionId, pairingPhase, pairingStatus,
    pairingRole,
    statusQ, peersQ, trustedQ, conditionsQ, audioQ, audioDevicesQ, audioStateQ, permissionsQ, windowsQ, isServer,
    onToggleEnabled, onSetMode, onPickRole, onSaveDeviceName, onSetPort, onDiscover, onAddManual,
    onStartPairing, onPickCode, onCancelPairing, onUnpair,
    onSaveConditions, onSetLayout, onSetPeerFlags, onSetPeerAddress, onSaveAudio,
    onStartAudioStream, onStopAudioStream, onTestAudioOutput,
    onControlPeer, onReleaseControl, onForwardTest, onNudgeMouse, onTogglePause,
  };
}

export type ShareModel = ReturnType<typeof useShareModel>;
