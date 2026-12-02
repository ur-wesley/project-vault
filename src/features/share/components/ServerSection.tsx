import { createSignal, For, onMount, Show, type Component } from "solid-js";
import { Badge } from "~/components/ui/badge";
import { Button } from "~/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "~/components/ui/card";
import { HotkeyRecorder } from "~/components/HotkeyRecorder";
import {
  SHORTCUT_ACTION_LABEL_KEYS,
  findShortcutConflicts,
  saveShortcutRegistry,
  type ShortcutAction,
} from "~/lib/shortcut-registry";
import { useShortcuts } from "~/lib/shortcut-context";
import { Separator } from "~/components/ui/separator";
import { useI18n } from "~/lib/i18n-context";
import { settingElementId } from "~/features/settings/lib/settings-index";
import {
  audioMutedOf,
  audioOutputVolumeOf,
  findSharePeer,
  peerDialCandidates,
  peerDisplayName,
  peerIp,
  shareFallbackPeer,
  shareHealthOf,
  windowBlockEntry,
  windowDisplayName,
  type PeerInfo,
  type TrustedPeer,
} from "~/types/dto/share";
import type { ShareModel, ShareT } from "../model/useShareModel";
import { ConnectedPeerCard } from "./ConnectedPeerCard";
import { BlockedAppsField } from "./BlockedAppsField";
import { AddressSelect, AudioReceiveLevel, DeviceSelect, PeerFlags, Row, Sw, SwitchModeSelect } from "./share-controls";

/** Server (controller) settings: Connected-now (incoming polled clients),
    trusted/paired clients with layout edges, Request control/test, flags,
    read-only dial-address picker (existing candidates, no new dial),
    edge/hotkey switch, pause toggle, blocked combobox+manual, audio
    receive. Reverse arch: the server NEVER browses/dials — no Rescan
    button, no manual client-IP add, no untrusted Connect list. Only
    clients dial/search servers. No client-only release-hotkey row. */
export const ServerSection: Component<{ m: ShareModel; t: ShareT }> = (props) => {
  const m = () => props.m;
  const t = (k: string, a?: Record<string, unknown>) => props.t(k, a);
  const shortcuts = useShortcuts();
  const { localeCode } = useI18n();
  const [manualEntry, setManualEntry] = createSignal("");
  const [pickedKey, setPickedKey] = createSignal<string | null>(null);

  onMount(() => {
    void m().windowsQ.refetch();
  });

  const status = () => m().statusQ.data;
  const enabled = () => status()?.enabled ?? false;
  const activePeer = () => (status()?.activePeer ?? status()?.connectedPeerId ?? null) as string | null;
  /** Edge-pin health for the Connected-now card (issue 4, live). */
  const health = () => shareHealthOf(status() ?? null);
  const statusPeers = () => status()?.peers ?? [];
  const connectedPeer = (): PeerInfo | TrustedPeer | null => {
    const id = activePeer();
    return id
      ? (findSharePeer(id, statusPeers(), m().trustedQ.data ?? [], m().peersQ.data ?? []) ??
          shareFallbackPeer(id))
      : null;
  };
  const peerName = (id: string | null) => {
    if (!id) return "";
    const hit = findSharePeer(id, m().trustedQ.data ?? [], statusPeers(), m().peersQ.data ?? []);
    return hit ? peerDisplayName(hit) || id : id;
  };
  const conditions = () => m().conditionsQ.data;
  const audio = () => m().audioQ.data;
  const audioState = () => m().audioStateQ.data ?? null;
  const audioDevices = () => m().audioDevicesQ.data ?? [];

  const edgeHint = () => {
    const layout = status()?.layout as Record<string, string> | null | undefined;
    const fromStatus = layout ? Object.values(layout) : [];
    const fromTrusted = (m().trustedQ.data ?? [])
      .map((p) => p.layoutPosition ?? "")
      .filter((s) => typeof s === "string" && s.length > 0);
    const edges = [...new Set([...fromStatus, ...fromTrusted])].filter(
      (s) => typeof s === "string" && s.length > 0,
    );
    if (edges.length === 0) return "right";
    return edges.join(" / ");
  };

  const blockedList = () => conditions()?.blockedApps ?? [];
  const windowOpts = () =>
    (m().windowsQ.data ?? []).map((w) => ({
      key: `${w.id}:${w.title}`,
      label: windowDisplayName(w),
      textValue: `${w.title} ${w.appName}`,
      entry: windowBlockEntry(w),
    }));
  const pickedOpt = () => windowOpts().find((o) => o.key === pickedKey()) ?? null;

  const addBlockedEntry = (raw: string) => {
    const c = conditions();
    if (!c) return;
    const clean = raw.trim();
    if (!clean) return;
    const lower = clean.toLowerCase();
    if (blockedList().some((s) => s.trim().toLowerCase() === lower)) return;
    void m().onSaveConditions({ ...c, blockedApps: [...blockedList(), clean] });
  };
  const removeBlockedEntry = (entry: string) => {
    const c = conditions();
    if (!c) return;
    void m().onSaveConditions({ ...c, blockedApps: blockedList().filter((s) => s !== entry) });
  };
  const addManual = () => {
    addBlockedEntry(manualEntry());
    setManualEntry("");
  };

  const shareConflictWarning = (action: "share:pause-toggle"): string | null => {
    const others = findShortcutConflicts(shortcuts.bindings())[action] ?? [];
    if (others.length === 0) return null;
    const names = others.map((a) => {
      const key = SHORTCUT_ACTION_LABEL_KEYS[a as ShortcutAction];
      return key ? t(key) : a;
    });
    return `${t("settings.shortcutsConflict")}: ${names.join(", ")}`;
  };
  const savePauseBinding = (keys: string[]) => {
    void (async () => {
      const next = { ...shortcuts.bindings(), ["share:pause-toggle"]: keys };
      await saveShortcutRegistry(next);
      shortcuts.reload();
    })();
  };
  const hotkeyRecorderLabels = () => ({
    noneLabel: t("settings.shortcutsNone"),
    pressKeysLabel: t("settings.shortcutsPressKeys"),
    clearHint: t("settings.shortcutsClearHint"),
    clearLabel: t("settings.shortcutsClear"),
  });

  return (
    <div class="flex flex-col gap-4">
      <Show when={activePeer()}>
        {(peer) => (
          <div class="flex items-center justify-between gap-4 rounded-md border border-emerald-500/20 bg-emerald-500/10 px-2.5 py-1.5">
            <span class="text-xs font-medium text-emerald-500">
              {t("settings.shareControlling", { peer: peerName(peer()) })}
            </span>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              class="h-6 text-[11px]"
              disabled={m().busy()}
              onClick={() => void m().onReleaseControl()}
            >
              {t("settings.shareRelease")}
            </Button>
          </div>
        )}
      </Show>
      <Show when={!activePeer() && (m().trustedQ.data ?? []).length > 0}>
        <p class="rounded-md border border-border/40 bg-muted/30 px-2.5 py-1.5 text-[11px] text-muted-foreground">
          Move mouse to the {edgeHint()} edge to control.
        </p>
      </Show>
      <div class="flex items-center gap-2">
        <Button
          type="button"
          variant="outline"
          size="sm"
          class="h-7 text-xs"
          disabled={m().busy()}
          onClick={() => void m().onTogglePause()}
        >
          {status()?.paused ? t("settings.shareResume") : t("settings.sharePause")}
        </Button>
        <Show when={status()?.paused}>
          <Badge variant="default" class="bg-amber-500/15 text-amber-500 border-amber-500/20">
            {t("settings.sharePaused")}
          </Badge>
        </Show>
      </div>

      <Card>
        <CardHeader class="pb-2">
          <div class="flex items-center justify-between">
            <CardTitle class="flex items-center gap-2">
              <span class="iconify mdi--lan-connect size-4 text-primary" aria-hidden="true" />
              {t("settings.shareConnectedPeer")}
            </CardTitle>
          </div>
          <CardDescription>{t("settings.shareConnectedPeerHint")}</CardDescription>
        </CardHeader>
        <CardContent class="flex flex-col gap-2" id={settingElementId("share-peers")}>
          <Show when={connectedPeer()}>
            {(peer) => (
              <ConnectedPeerCard
                peer={peer()}
                layout={status()?.layout as Record<string, string> | null | undefined}
                edgeFallback={edgeHint()}
                locale={localeCode()}
                enabled={enabled()}
                busy={m().busy()}
                t={t}
                health={health()}
                onControl={(id) => void m().onControlPeer(id)}
                onRelease={() => void m().onReleaseControl()}
                onTest={(id) => void m().onForwardTest(id)}
              />
            )}
          </Show>
          <Show when={(m().trustedQ.data ?? []).length === 0 && !connectedPeer()}>
            <p class="text-xs text-muted-foreground">{t("settings.shareNoPeers")}</p>
          </Show>
          <div class="flex flex-col gap-2" id={settingElementId("share-trusted")}>
            <For each={m().trustedQ.data ?? []}>
              {(peer) => (
                <div class="flex flex-col gap-1 rounded-md border border-border/40 bg-muted/30 p-2.5">
                  <div class="flex items-center justify-between gap-3">
                    <div class="flex min-w-0 flex-col">
                      <span class="truncate text-sm font-medium">{peerDisplayName(peer)}</span>
                      <span class="truncate font-mono text-[11px] text-muted-foreground">{peerIp(peer)}</span>
                      <Show when={peerDialCandidates(peer).length > 1}>
                        <div class="pt-1">
                          <AddressSelect
                            candidates={peerDialCandidates(peer)}
                            value={peerIp(peer)}
                            port={peer.port}
                            disabled={m().busy()}
                            label={t("settings.shareDialAddress")}
                            onPick={(ip) => void m().onSetPeerAddress(peer.id, ip)}
                          />
                        </div>
                      </Show>
                      <Show when={activePeer() === peer.id}>
                        <Badge
                          variant="default"
                          class="mt-1 w-fit bg-emerald-500/15 text-emerald-500 border-emerald-500/20"
                        >
                          controlling
                        </Badge>
                      </Show>
                    </div>
                    <div class="flex shrink-0 flex-wrap items-center justify-end gap-2">
                      <Show
                        when={activePeer() === peer.id}
                        fallback={
                          <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            class="h-7 text-xs"
                            disabled={m().busy() || !enabled()}
                            title="Queue a control request — the client dials this server and picks it up on its next poll (server never dials out)"
                            onClick={() => void m().onControlPeer(peer.id)}
                          >
                            Request control
                          </Button>
                        }
                      >
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          class="h-7 text-xs"
                          disabled={m().busy()}
                          onClick={() => void m().onReleaseControl()}
                        >
                          {t("settings.shareRelease")}
                        </Button>
                      </Show>
                      <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        class="h-7 text-xs"
                        title="Queue Enter + nudge + A tap — the client pulls it on its next poll (server never dials out)"
                        disabled={m().busy() || !enabled()}
                        onClick={() => void m().onForwardTest(peer.id)}
                      >
                        Request test
                      </Button>
                      <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        class="h-7 text-xs"
                        disabled={m().busy()}
                        onClick={() =>
                          void m().onSetLayout(peer.id, peer.layoutPosition === "left" ? "right" : "left")
                        }
                      >
                        <span class="iconify mdi--swap-horizontal size-3.5" aria-hidden="true" />
                        {t(peer.layoutPosition === "left" ? "settings.shareLeft" : "settings.shareRight")}
                      </Button>
                      <Button
                        type="button"
                        variant="ghost"
                        size="sm"
                        class="h-7 text-xs text-destructive"
                        disabled={m().busy()}
                        onClick={() => void m().onUnpair(peer.id)}
                      >
                        {t("settings.shareUnpair")}
                      </Button>
                    </div>
                  </div>
                  <div class="flex flex-wrap items-center gap-1 pt-1">
                    <For each={["left", "right", "above", "below"] as const}>
                      {(pos) => (
                        <Button
                          type="button"
                          variant={peer.layoutPosition === pos ? "outline" : "ghost"}
                          size="sm"
                          class="h-6 px-2 text-[11px]"
                          disabled={m().busy()}
                          onClick={() => void m().onSetLayout(peer.id, pos)}
                        >
                          {pos}
                        </Button>
                      )}
                    </For>
                  </div>
                  <PeerFlags
                    peer={peer}
                    disabled={m().busy()}
                    labels={{
                      mouse: t("settings.shareMouse"),
                      keyboard: t("settings.shareKeyboard"),
                      clipboard: t("settings.shareClipboard"),
                      audio: t("settings.shareAudio"),
                    }}
                    onFlag={(id, f) => void m().onSetPeerFlags(id, f)}
                  />
                </div>
              )}
            </For>
          </div>
        </CardContent>
      </Card>

      <Card>
        <CardContent class="flex flex-col gap-2 pt-4" id={settingElementId("share-conditions")}>
          <Show when={conditions()}>
            {(c) => (
              <>
                <Row
                  label={t("settings.shareSwitchMode")}
                  hint={t("settings.shareSwitchModeHint")}
                  control={
                    <SwitchModeSelect
                      value={c().switchMode}
                      disabled={m().busy()}
                      labels={{
                        edge: t("settings.shareSwitchEdge"),
                        hotkey: t("settings.shareSwitchHotkey"),
                        both: t("settings.shareSwitchBoth"),
                      }}
                      onPick={(v) => void m().onSaveConditions({ ...c(), switchMode: v })}
                    />
                  }
                />
                <Separator />
                <Row
                  label={t("settings.sharePauseFullscreen")}
                  hint={t("settings.sharePauseFullscreenHint")}
                  control={
                    <Sw
                      checked={c().pauseOnFullscreen}
                      label={t("settings.sharePauseFullscreen")}
                      disabled={m().busy()}
                      onChange={(v) => void m().onSaveConditions({ ...c(), pauseOnFullscreen: v })}
                    />
                  }
                />
                <Separator />
                <Row
                  label={t("settings.shareClipboardShare")}
                  hint={t("settings.shareClipboardShareHint")}
                  control={
                    <Sw
                      checked={c().clipboardEnabled}
                      label={t("settings.shareClipboardShare")}
                      disabled={m().busy()}
                      onChange={(v) => void m().onSaveConditions({ ...c(), clipboardEnabled: v })}
                    />
                  }
                />
                <Separator />
                <Row
                  label={t("settings.sharePauseHotkey")}
                  hint={t("settings.sharePauseHotkeyHint")}
                  control={
                    <HotkeyRecorder
                      keys={shortcuts.bindings()["share:pause-toggle"] ?? []}
                      busy={m().busy()}
                      conflictWarning={shareConflictWarning("share:pause-toggle")}
                      noneLabel={hotkeyRecorderLabels().noneLabel}
                      pressKeysLabel={hotkeyRecorderLabels().pressKeysLabel}
                      clearHint={hotkeyRecorderLabels().clearHint}
                      clearLabel={hotkeyRecorderLabels().clearLabel}
                      onSave={(keys) => savePauseBinding(keys)}
                      onRecordingChange={(rec) => shortcuts.setRecording(rec)}
                    />
                  }
                />
                <BlockedAppsField
                  t={props.t}
                  busy={m().busy()}
                  windowsFetching={m().windowsQ.isFetching}
                  windowOpts={windowOpts()}
                  pickedOpt={pickedOpt()}
                  blockedList={blockedList()}
                  manualEntry={manualEntry()}
                  setManualEntry={setManualEntry}
                  onPickWindow={(entry) => addBlockedEntry(entry)}
                  onClearPicked={() => setPickedKey(null)}
                  onRemoveEntry={(entry) => removeBlockedEntry(entry)}
                  onAddManual={addManual}
                  onRefreshWindows={() => void m().windowsQ.refetch()}
                />
              </>
            )}
          </Show>
          <div id={settingElementId("share-audio")} class="flex flex-col gap-2">
            <Show when={audio()}>
              {(a) => (
                <>
                  <Separator />
                  <p class="text-[11px] text-muted-foreground">{t("settings.shareAudioReceiveHint")}</p>
                  <Row
                    label={t("settings.shareAudioEnabled")}
                    hint={t("settings.shareAudioEnabledHint")}
                    control={
                      <Sw
                        checked={a().enabled}
                        label={t("settings.shareAudioEnabled")}
                        disabled={m().busy()}
                        onChange={(v) => void m().onSaveAudio({ ...a(), enabled: v })}
                      />
                    }
                  />
                  <Separator />
                  <AudioReceiveLevel
                    volume={audioOutputVolumeOf(a())}
                    muted={audioMutedOf(a())}
                    disabled={m().busy()}
                    labels={{
                      volume: t("settings.shareAudioVolume"),
                      volumeHint: t("settings.shareAudioVolumeHint"),
                      mute: t("settings.shareAudioMute"),
                      muteHint: t("settings.shareAudioMuteHint"),
                    }}
                    onVolume={(v) => void m().onSaveAudio({ ...a(), outputVolume: v })}
                    onMuted={(v) => void m().onSaveAudio({ ...a(), muted: v })}
                  />
                  <Separator />
                  <Row
                    label={t("settings.shareAudioStatus")}
                    hint={t("settings.shareAudioStatusHint")}
                    control={
                      <div class="flex items-center gap-2">
                        <Show
                          when={audioState()?.receiving}
                          fallback={<Badge variant="secondary">{t("settings.shareAudioIdle")}</Badge>}
                        >
                          <Badge variant="default" class="bg-sky-500/15 text-sky-500 border-sky-500/20">
                            <span class="size-2 rounded-full bg-sky-500 animate-pulse" />
                            {t("settings.shareAudioReceiving")}
                          </Badge>
                        </Show>
                      </div>
                    }
                  />
                  <Show when={typeof audioState()?.lastError === "string" && (audioState()?.lastError?.length ?? 0) > 0}>
                    <p class="flex items-start gap-1.5 rounded-md border border-destructive/30 bg-destructive/10 px-2.5 py-1.5 text-[11px] text-destructive">
                      <span class="iconify mdi--alert-outline size-3.5 shrink-0 mt-px" aria-hidden="true" />
                      {audioState()?.lastError ?? ""}
                    </p>
                  </Show>
                  <Show when={audioDevices().length === 0}>
                    <span class="text-[11px] text-muted-foreground">{t("settings.shareAudioNoDevices")}</span>
                  </Show>
                  <Show when={audioDevices().length > 0}>
                    <Row
                      label={t("settings.shareAudioDevice")}
                      hint={audioState()?.captureSource || t("settings.shareAudioDeviceHint")}
                      control={
                        <DeviceSelect
                          devices={audioDevices()}
                          value={a().deviceId ?? null}
                          disabled={m().busy()}
                          defaultLabel={t("settings.shareAudioDefaultDevice")}
                          onPick={(id) => void m().onSaveAudio({ ...a(), deviceId: id })}
                        />
                      }
                    />
                  </Show>
                </>
              )}
            </Show>
          </div>
        </CardContent>
      </Card>
    </div>
  );
};
