import { createSignal, Show, type Component } from "solid-js";
import { Badge } from "~/components/ui/badge";
import { Button } from "~/components/ui/button";
import { Separator } from "~/components/ui/separator";
import { TextField, TextFieldInput } from "~/components/ui/text-field";
import {
  audioInputGainOf,
  audioMutedOf,
  audioOutputVolumeOf,
  normalizeAudioConfig,
  type AudioConfig,
} from "~/types/dto/share";
import type { ShareModel, ShareT } from "../model/useShareModel";
import { AudioReceiveLevel, DeviceSelect, Row, SignalLevelBar, Sw } from "./share-controls";

const BITRATE_OPTIONS = [64000, 96000, 128000] as const;

export const ShareAudioPanel: Component<{
  role: "server" | "client";
  m: ShareModel;
  t: ShareT;
  audioTarget?: string | null;
}> = (props) => {
  const m = () => props.m;
  const t = (k: string, a?: Record<string, unknown>) => props.t(k, a);
  const [showAdvanced, setShowAdvanced] = createSignal(false);
  const audio = () => m().audioQ.data;
  const audioState = () => m().audioStateQ.data ?? null;
  const devices = () => m().audioDevicesQ.data ?? [];
  const inputDevices = () => devices().filter((d) => d.kind === "input");
  const outputDevices = () => devices().filter((d) => d.kind === "output");

  const save = (patch: Partial<AudioConfig>) => {
    const cur = audio();
    if (!cur) return;
    void m().onSaveAudio(normalizeAudioConfig({ ...cur, ...patch }));
  };

  const showReceive = () => props.role === "server" || Boolean(audio()?.bidirectional);
  const showSend = () => props.role === "client" || Boolean(audio()?.bidirectional);
  const masterLabel = () =>
    props.role === "server" ? t("settings.shareAudioAllowIncoming") : t("settings.shareAudioShareFromDevice");
  const masterHint = () =>
    props.role === "server" ? t("settings.shareAudioAllowIncomingHint") : t("settings.shareAudioShareFromDeviceHint");

  return (
    <Show when={audio()}>
      {(a) => (
        <div class="flex flex-col gap-2">
          <Row
            label={masterLabel()}
            hint={masterHint()}
            control={
              <Sw
                checked={a().enabled}
                label={masterLabel()}
                disabled={m().busy()}
                onChange={(v) => save({ enabled: v })}
              />
            }
          />

          <Show when={a().enabled && showReceive()}>
            <Separator />
            <Row
              label={t("settings.shareAudioOutputDevice")}
              hint={audioState()?.activeOutputDevice || t("settings.shareAudioOutputDeviceHint")}
              control={
                <div class="flex items-center gap-2">
                  <Show when={outputDevices().length > 0}>
                    <DeviceSelect
                      devices={outputDevices()}
                      value={a().outputDeviceId ?? null}
                      disabled={m().busy()}
                      defaultLabel={t("settings.shareAudioDefaultDevice")}
                      onPick={(id) => save({ outputDeviceId: id })}
                    />
                  </Show>
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    class="h-9 shrink-0 text-xs"
                    disabled={m().busy()}
                    onClick={() => void m().onTestAudioOutput()}
                  >
                    {t("settings.shareAudioTest")}
                  </Button>
                </div>
              }
            />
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
              onVolume={(v) => save({ outputVolume: v })}
              onMuted={(v) => save({ muted: v })}
            />
          </Show>

          <Show when={a().enabled && showSend()}>
            <Separator />
            <Row
              label={t("settings.shareSystemAudio")}
              hint={t("settings.shareSystemAudioHint")}
              control={
                <Sw
                  checked={a().shareSystem}
                  label={t("settings.shareSystemAudio")}
                  disabled={m().busy()}
                  onChange={(v) => save({ shareSystem: v })}
                />
              }
            />
            <Show when={a().shareSystem}>
              <Show when={outputDevices().length > 0}>
                <Row
                  label={t("settings.shareAudioSystemDevice")}
                  hint={t("settings.shareAudioSystemDeviceHint")}
                  control={
                    <DeviceSelect
                      devices={outputDevices()}
                      value={a().systemDeviceId ?? null}
                      disabled={m().busy()}
                      defaultLabel={t("settings.shareAudioDefaultDevice")}
                      onPick={(id) => save({ systemDeviceId: id })}
                    />
                  }
                />
              </Show>
              <Row
                label={t("settings.shareAudioMuteLocal")}
                hint={t("settings.shareAudioMuteLocalHint")}
                control={
                  <Sw
                    checked={a().muteLocalOutput !== false}
                    label={t("settings.shareAudioMuteLocal")}
                    disabled={m().busy()}
                    onChange={(v) => save({ muteLocalOutput: v })}
                  />
                }
              />
              <p class="flex items-start gap-1.5 rounded-md border border-border/50 bg-muted/40 px-2.5 py-1.5 text-[11px] text-muted-foreground">
                <span class="iconify mdi--information-outline size-3.5 shrink-0 mt-px" aria-hidden="true" />
                {t("settings.shareAudioLoopbackNote")}
              </p>
            </Show>
            <Separator />
            <Row
              label={t("settings.shareMic")}
              hint={t("settings.shareMicHint")}
              control={
                <Sw
                  checked={a().shareMic}
                  label={t("settings.shareMic")}
                  disabled={m().busy()}
                  onChange={(v) => save({ shareMic: v })}
                />
              }
            />
            <Show when={a().shareMic}>
              <Show when={inputDevices().length > 0}>
                <Row
                  label={t("settings.shareAudioMicDevice")}
                  hint={t("settings.shareAudioMicDeviceHint")}
                  control={
                    <DeviceSelect
                      devices={inputDevices()}
                      value={a().micDeviceId ?? a().deviceId ?? null}
                      disabled={m().busy()}
                      defaultLabel={t("settings.shareAudioDefaultDevice")}
                      onPick={(id) => save({ micDeviceId: id, deviceId: id })}
                    />
                  }
                />
              </Show>
              <Row
                label={t("settings.shareAudioInputGain")}
                hint={t("settings.shareAudioInputGainHint")}
                control={
                  <div class="flex items-center gap-2">
                    <input
                      type="range"
                      min={0}
                      max={100}
                      step={1}
                      value={audioInputGainOf(a())}
                      disabled={m().busy()}
                      aria-label={t("settings.shareAudioInputGain")}
                      class="h-1.5 w-36 cursor-pointer appearance-none rounded-full bg-muted accent-primary disabled:cursor-not-allowed disabled:opacity-50"
                      onChange={(e) => {
                        const v = Number.parseInt(e.currentTarget.value, 10);
                        if (Number.isFinite(v)) save({ inputGain: v });
                      }}
                    />
                    <span class="w-10 shrink-0 text-right font-mono text-xs text-muted-foreground">
                      {audioInputGainOf(a())}%
                    </span>
                  </div>
                }
              />
              <Row
                label={t("settings.shareAudioMicMode")}
                hint={t("settings.shareAudioMicModeHint")}
                control={
                  <div class="flex items-center gap-1">
                    <Button
                      type="button"
                      variant={(a().micMode ?? "always") === "always" ? "outline" : "ghost"}
                      size="sm"
                      class="h-7 px-2.5 text-xs"
                      disabled={m().busy()}
                      onClick={() => save({ micMode: "always" })}
                    >
                      {t("settings.shareAudioMicAlways")}
                    </Button>
                    <Button
                      type="button"
                      variant={a().micMode === "pushtotalk" ? "outline" : "ghost"}
                      size="sm"
                      class="h-7 px-2.5 text-xs"
                      disabled={m().busy()}
                      onClick={() => save({ micMode: "pushtotalk" })}
                    >
                      {t("settings.shareAudioMicPtt")}
                    </Button>
                  </div>
                }
              />
              <Show when={a().micMode === "pushtotalk"}>
                <Row
                  label={t("settings.shareAudioPttKey")}
                  hint={t("settings.shareAudioPttKeyHint")}
                  control={
                    <TextField value={a().pttHotkey ?? ""} onChange={(v) => save({ pttHotkey: v })} class="w-32">
                      <TextFieldInput type="text" placeholder="V / F13" disabled={m().busy()} class="h-8 font-mono text-xs" />
                    </TextField>
                  }
                />
              </Show>
            </Show>
            <Separator />
            <Row
              label={t("settings.shareAudioAutoStart")}
              hint={t("settings.shareAudioAutoStartHint")}
              control={
                <Sw
                  checked={Boolean(a().autoStart)}
                  label={t("settings.shareAudioAutoStart")}
                  disabled={m().busy()}
                  onChange={(v) => save({ autoStart: v })}
                />
              }
            />
          </Show>

          <Separator />
          <Row
            label={t("settings.shareAudioStatus")}
            hint={
              props.role === "server"
                ? audioState()?.activeOutputDevice || t("settings.shareAudioStatusHint")
                : audioState()?.activeCaptureDevice || t("settings.shareAudioStatusHint")
            }
            control={
              <div class="flex flex-wrap items-center gap-2">
                <Show when={showReceive()}>
                  <SignalLevelBar
                    level={audioState()?.rxLevel ?? 0}
                    active={Boolean(audioState()?.receiving)}
                    label={t("settings.shareAudioSignalLevel")}
                  />
                  <Show when={audioState()?.receiving} fallback={<Badge variant="secondary">{t("settings.shareAudioIdle")}</Badge>}>
                    <Badge variant="default" class="bg-sky-500/15 text-sky-500 border-sky-500/20">
                      <span class="size-2 rounded-full bg-sky-500 animate-pulse" />
                      {t("settings.shareAudioReceiving")}
                    </Badge>
                  </Show>
                </Show>
                <Show when={showSend()}>
                  <SignalLevelBar
                    level={audioState()?.txLevel ?? 0}
                    active={Boolean(audioState()?.streaming)}
                    label={t("settings.shareAudioSignalLevel")}
                  />
                  <Show
                    when={audioState()?.streaming}
                    fallback={
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        class="h-7 text-xs"
                        disabled={m().busy() || !a().enabled || !(props.audioTarget ?? m().trustedQ.data?.[0]?.id)}
                        onClick={() => {
                          const target = props.audioTarget ?? m().trustedQ.data?.[0]?.id;
                          if (target) void m().onStartAudioStream(target);
                        }}
                      >
                        {t("settings.shareAudioStart")}
                      </Button>
                    }
                  >
                    <Badge variant="default" class="bg-emerald-500/15 text-emerald-500 border-emerald-500/20">
                      <span class="size-2 rounded-full bg-emerald-500 animate-pulse" />
                      {t("settings.shareAudioStreaming")}
                    </Badge>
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
                </Show>
              </div>
            }
          />

          <div>
            <Button
              type="button"
              variant="ghost"
              size="sm"
              class="h-6 px-1.5 text-[11px] text-muted-foreground"
              onClick={() => setShowAdvanced((v) => !v)}
            >
              <span
                class={showAdvanced() ? "iconify mdi--chevron-up size-3.5 mr-1" : "iconify mdi--chevron-down size-3.5 mr-1"}
                aria-hidden="true"
              />
              {t("settings.shareAudioAdvanced")}
            </Button>
          </div>
          <Show when={showAdvanced()}>
            <div class="flex flex-col gap-2 rounded-md border border-border/40 bg-muted/20 p-2.5">
              <Row
                label={t("settings.shareAudioBidirectional")}
                hint={t("settings.shareAudioBidirectionalHint")}
                control={
                  <Sw
                    checked={Boolean(a().bidirectional)}
                    label={t("settings.shareAudioBidirectional")}
                    disabled={m().busy()}
                    onChange={(v) => save({ bidirectional: v })}
                  />
                }
              />
              <Show when={a().bidirectional}>
                <p class="flex items-start gap-1.5 rounded-md border border-warning/30 bg-warning/10 px-2.5 py-1.5 text-[11px] text-warning">
                  <span class="iconify mdi--alert-outline size-3.5 shrink-0 mt-px" aria-hidden="true" />
                  {t("settings.shareAudioEchoWarning")}
                </p>
              </Show>
              <Show when={showSend()}>
                <Separator />
                <Row
                  label={t("settings.shareAudioQuality")}
                  hint={t("settings.shareAudioQualityHint")}
                  control={
                    <div class="flex flex-wrap items-center gap-1">
                      {BITRATE_OPTIONS.map((bps) => (
                        <Button
                          type="button"
                          variant={(a().bitrate ?? 96000) === bps ? "outline" : "ghost"}
                          size="sm"
                          class="h-7 px-2 text-xs font-mono"
                          disabled={m().busy()}
                          onClick={() => save({ bitrate: bps })}
                        >
                          {Math.round(bps / 1000)}k
                        </Button>
                      ))}
                      <Button
                        type="button"
                        variant={(a().channels ?? 2) === 2 ? "outline" : "ghost"}
                        size="sm"
                        class="h-7 px-2 text-xs"
                        disabled={m().busy()}
                        onClick={() => save({ channels: (a().channels ?? 2) === 2 ? 1 : 2 })}
                      >
                        {(a().channels ?? 2) === 2 ? t("settings.shareAudioStereo") : t("settings.shareAudioMono")}
                      </Button>
                    </div>
                  }
                />
              </Show>
            </div>
          </Show>

          <Show when={devices().length === 0}>
            <span class="text-[11px] text-muted-foreground">{t("settings.shareAudioNoDevices")}</span>
          </Show>
          <Show when={typeof audioState()?.lastError === "string" && (audioState()?.lastError?.length ?? 0) > 0}>
            <p class="flex items-start gap-1.5 rounded-md border border-destructive/30 bg-destructive/10 px-2.5 py-1.5 text-[11px] text-destructive">
              <span class="iconify mdi--alert-outline size-3.5 shrink-0 mt-px" aria-hidden="true" />
              {audioState()?.lastError ?? ""}
            </p>
          </Show>
        </div>
      )}
    </Show>
  );
};
