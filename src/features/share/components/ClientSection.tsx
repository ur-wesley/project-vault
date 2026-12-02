import { For, Show, type Component } from "solid-js";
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
import { TextField, TextFieldInput } from "~/components/ui/text-field";
import { settingElementId } from "~/features/settings/lib/settings-index";
import {
  findSharePeer,
  peerDialCandidates,
  peerDisplayName,
  peerIp,
  sharePeerKey,
  type PeerInfo,
  type TrustedPeer,
} from "~/types/dto/share";
import type { ShareModel, ShareT } from "../model/useShareModel";
import { AddressSelect, DeviceSelect, Row, Sw } from "./share-controls";

/** Client (controlled) settings: controller status + Release, release
    hotkey (Esc always), audio send. No layout edges, switch, pause,
    blocked, or forward Test/Control gates. */
export const ClientSection: Component<{ m: ShareModel; t: ShareT }> = (props) => {
  const m = () => props.m;
  const t = (k: string, a?: Record<string, unknown>) => props.t(k, a);
  const shortcuts = useShortcuts();

  const status = () => m().statusQ.data;
  const enabled = () => status()?.enabled ?? false;
  const controlledId = () => {
    const s = status();
    if (!s || (s.mode ?? "") !== "client" || !enabled()) return null;
    const id =
      s.controlledBy ?? s.controlled_by ?? s.controllerId ?? s.controller_id ?? s.activePeer ?? s.connectedPeerId ?? null;
    return (typeof id === "string" && id.length > 0 ? id : null) as string | null;
  };
  const peerName = (id: string | null) => {
    if (!id) return "";
    const hit = findSharePeer(id, m().trustedQ.data ?? [], status()?.peers ?? [], m().peersQ.data ?? []);
    return hit ? peerDisplayName(hit) || id : id;
  };
  const audio = () => m().audioQ.data;
  const audioState = () => m().audioStateQ.data ?? null;
  const audioDevices = () => m().audioDevicesQ.data ?? [];
  const audioTarget = () => controlledId() ?? m().trustedQ.data?.[0]?.id ?? null;

  const untrustedPeers = () => {
    const known = new Set<string>();
    for (const p of m().trustedQ.data ?? []) {
      known.add(sharePeerKey(p));
      known.add(p.id);
      if (p.fingerprint) known.add(p.fingerprint);
    }
    const seen = new Set<string>();
    return (m().peersQ.data ?? []).filter((p: PeerInfo) => {
      const key = sharePeerKey(p);
      if (known.has(key) || known.has(p.id) || (p.fingerprint !== "" && known.has(p.fingerprint)) || seen.has(key))
        return false;
      seen.add(key);
      return true;
    });
  };

  const shareConflictWarning = (action: "share:release"): string | null => {
    const others = findShortcutConflicts(shortcuts.bindings())[action] ?? [];
    if (others.length === 0) return null;
    const names = others.map((a) => {
      const key = SHORTCUT_ACTION_LABEL_KEYS[a as ShortcutAction];
      return key ? t(key) : a;
    });
    return `${t("settings.shortcutsConflict")}: ${names.join(", ")}`;
  };
  const saveReleaseBinding = (keys: string[]) => {
    void (async () => {
      const next = { ...shortcuts.bindings(), ["share:release"]: keys };
      await saveShortcutRegistry(next);
      shortcuts.reload();
      // Compat: mirror the binding to `lock_hotkey` so the capture hook
      // (LOCK_VK) honors the extra release key; Esc always releases.
      const c = m().conditionsQ.data;
      if (c) await m().onSaveConditions({ ...c, lockHotkey: keys.join("+") });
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
      <Show
        when={controlledId()}
        fallback={
          <p class="rounded-md border border-border/40 bg-muted/30 px-2.5 py-1.5 text-xs text-muted-foreground">
            {t("settings.shareControlClientHint")}
          </p>
        }
      >
        {(peer) => (
          <div class="flex items-center justify-between gap-4 rounded-md border border-amber-500/20 bg-amber-500/10 px-2.5 py-1.5">
            <span class="text-xs font-medium text-amber-500">
              {t("settings.shareControlledBy", { peer: peerName(peer()) })}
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

      <Card>
        <CardHeader class="pb-2">
          <div class="flex items-center justify-between">
            <CardTitle class="flex items-center gap-2">
              <span class="iconify mdi--lan-connect size-4 text-primary" aria-hidden="true" />
              {t("settings.shareConnectedPeer")}
            </CardTitle>
            <Button
              type="button"
              variant="outline"
              size="sm"
              class="h-7 text-xs gap-1"
              disabled={m().busy() || !enabled()}
              onClick={() => void m().onDiscover()}
            >
              <span class="iconify mdi--refresh size-3.5" aria-hidden="true" />
              {t("settings.shareRescan")}
            </Button>
          </div>
          <CardDescription>{t("settings.shareConnectedPeerHint")}</CardDescription>
        </CardHeader>
        <CardContent class="flex flex-col gap-2" id={settingElementId("share-peers")}>
          <Show when={(m().trustedQ.data ?? []).length === 0 && untrustedPeers().length === 0}>
            <p class="text-xs text-muted-foreground">{t("settings.shareNoPeers")}</p>
          </Show>
          <div class="flex flex-col gap-2" id={settingElementId("share-trusted")}>
            <For each={m().trustedQ.data ?? []}>
              {(peer: TrustedPeer) => (
                <div class="flex items-center justify-between gap-3 rounded-md border border-border/40 bg-muted/30 p-2.5">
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
                    <Show when={controlledId() === peer.id}>
                      <Badge
                        variant="default"
                        class="mt-1 w-fit bg-amber-500/15 text-amber-500 border-amber-500/20"
                      >
                        controlled by
                      </Badge>
                    </Show>
                  </div>
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    class="h-7 shrink-0 text-xs text-destructive"
                    disabled={m().busy()}
                    onClick={() => void m().onUnpair(peer.id)}
                  >
                    {t("settings.shareUnpair")}
                  </Button>
                </div>
              )}
            </For>
          </div>
          <For each={untrustedPeers()}>
            {(peer: PeerInfo) => (
              <div class="flex items-center justify-between gap-3 rounded-md border border-border/40 bg-muted/30 p-2.5">
                <div class="flex min-w-0 flex-col">
                  <span class="truncate text-sm font-medium">{peerDisplayName(peer)}</span>
                  <Show
                    when={peerDialCandidates(peer).length > 1}
                    fallback={
                      <span class="truncate font-mono text-[11px] text-muted-foreground">
                        {peerIp(peer)}:{peer.port}
                      </span>
                    }
                  >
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
                </div>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  class="h-7 shrink-0 text-xs"
                  disabled={m().busy()}
                  onClick={() => void m().onStartPairing({ peerId: peer.id })}
                >
                  {t("settings.shareConnect")}
                </Button>
              </div>
            )}
          </For>
          <div class="flex items-end gap-2 pt-1">
            <TextField value={m().manualIp()} onChange={m().setManualIp} class="flex-1">
              <TextFieldInput
                type="text"
                placeholder={t("settings.shareManualIp")}
                disabled={m().busy()}
                class="h-9 font-mono text-xs"
              />
            </TextField>
            <Button
              type="button"
              variant="outline"
              size="sm"
              class="h-9"
              disabled={m().busy()}
              onClick={() => void m().onAddManual()}
            >
              {t("settings.shareAdd")}
            </Button>
          </div>
        </CardContent>
      </Card>

      <Card>
        <CardContent class="flex flex-col gap-2 pt-4" id={settingElementId("share-conditions")}>
          <Row
            label={t("settings.shareReleaseHotkey")}
            hint={t("settings.shareReleaseHotkeyHint")}
            control={
              <HotkeyRecorder
                keys={shortcuts.bindings()["share:release"] ?? []}
                busy={m().busy()}
                conflictWarning={shareConflictWarning("share:release")}
                noneLabel={hotkeyRecorderLabels().noneLabel}
                pressKeysLabel={hotkeyRecorderLabels().pressKeysLabel}
                clearHint={hotkeyRecorderLabels().clearHint}
                clearLabel={hotkeyRecorderLabels().clearLabel}
                onSave={(keys) => saveReleaseBinding(keys)}
                onRecordingChange={(rec) => shortcuts.setRecording(rec)}
              />
            }
          />
          <div id={settingElementId("share-audio")} class="flex flex-col gap-2">
            <Show when={audio()}>
              {(a) => (
                <>
                  <Separator />
                  <p class="text-[11px] text-muted-foreground">{t("settings.shareAudioSendHint")}</p>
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
                  <Row
                    label={t("settings.shareMic")}
                    hint={t("settings.shareMicHint")}
                    control={
                      <Sw
                        checked={a().shareMic}
                        label={t("settings.shareMic")}
                        disabled={m().busy()}
                        onChange={(v) => void m().onSaveAudio({ ...a(), shareMic: v })}
                      />
                    }
                  />
                  <Separator />
                  <Row
                    label={t("settings.shareSystemAudio")}
                    hint={t("settings.shareSystemAudioHint")}
                    control={
                      <Sw
                        checked={a().shareSystem}
                        label={t("settings.shareSystemAudio")}
                        disabled={m().busy()}
                        onChange={(v) => void m().onSaveAudio({ ...a(), shareSystem: v })}
                      />
                    }
                  />
                  <Separator />
                  <Row
                    label={t("settings.shareAudioDevice")}
                    hint={audioState()?.captureSource || t("settings.shareAudioDeviceHint")}
                    control={
                      <Show
                        when={audioDevices().length > 0}
                        fallback={
                          <span class="text-[11px] text-muted-foreground">
                            {t("settings.shareAudioNoDevices")}
                          </span>
                        }
                      >
                        <DeviceSelect
                          devices={audioDevices()}
                          value={a().deviceId ?? null}
                          disabled={m().busy()}
                          defaultLabel={t("settings.shareAudioDefaultDevice")}
                          onPick={(id) => void m().onSaveAudio({ ...a(), deviceId: id })}
                        />
                      </Show>
                    }
                  />
                  <Separator />
                  <Row
                    label={t("settings.shareAudioStatus")}
                    hint={t("settings.shareAudioStatusHint")}
                    control={
                      <div class="flex items-center gap-2">
                        <Show
                          when={audioState()?.streaming}
                          fallback={<Badge variant="secondary">{t("settings.shareAudioIdle")}</Badge>}
                        >
                          <Badge variant="default" class="bg-emerald-500/15 text-emerald-500 border-emerald-500/20">
                            <span class="size-2 rounded-full bg-emerald-500 animate-pulse" />
                            {t("settings.shareAudioStreaming")}
                          </Badge>
                        </Show>
                        <Show
                          when={audioState()?.streaming}
                          fallback={
                            <Button
                              type="button"
                              variant="outline"
                              size="sm"
                              class="h-7 text-xs"
                              disabled={m().busy() || !a().enabled || !audioTarget()}
                              onClick={() => {
                                const id = audioTarget();
                                if (id) void m().onStartAudioStream(id);
                              }}
                            >
                              {t("settings.shareAudioStart")}
                            </Button>
                          }
                        >
                          <Button
                            type="button"
                            variant="outline"
                            size="sm"
                            class="h-7 text-xs"
                            disabled={m().busy()}
                            onClick={() => void m().onStopAudioStream()}
                          >
                            {t("settings.shareAudioStop")}
                          </Button>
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
                </>
              )}
            </Show>
          </div>
        </CardContent>
      </Card>
    </div>
  );
};
