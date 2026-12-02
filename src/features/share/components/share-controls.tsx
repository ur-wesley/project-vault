import type { Component } from "solid-js";
import { Button } from "~/components/ui/button";
import { Select } from "~/components/ui/select";
import { Switch, SwitchControl, SwitchThumb } from "~/components/ui/switch";
import type { ShareMode, ShareSwitchMode, TrustedPeer } from "~/types/dto";

export type RowProps = {
  label: string;
  hint: string;
  control: unknown;
};

export const Row: Component<RowProps> = (props) => (
  <div class="flex items-center justify-between gap-4 py-1">
    <div class="flex flex-col gap-0.5">
      <span class="text-sm font-medium">{props.label}</span>
      <span class="text-xs text-muted-foreground">{props.hint}</span>
    </div>
    {props.control as never}
  </div>
);

export function Sw(props: {
  checked: boolean;
  label: string;
  disabled: boolean;
  onChange: (v: boolean) => void;
}) {
  return (
    <Switch checked={props.checked} onChange={props.onChange} disabled={props.disabled} aria-label={props.label}>
      <SwitchControl>
        <SwitchThumb />
      </SwitchControl>
    </Switch>
  );
}

type Opt = { value: string; label: string; textValue: string };

export function ModeSelect(props: {
  value: ShareMode;
  disabled: boolean;
  t: (k: string) => string;
  onPick: (m: ShareMode) => void;
}) {
  const opts: Opt[] = [
    { value: "server", label: props.t("settings.shareModeServer"), textValue: "Server" },
    { value: "client", label: props.t("settings.shareModeClient"), textValue: "Client" },
  ];
  const cur = () => opts.find((o) => o.value === props.value) ?? opts[0];
  return (
    <Select<Opt>
      options={opts}
      optionValue="value"
      optionTextValue="textValue"
      value={cur()}
      onChange={(o) => {
        if (o) props.onPick(o.value as ShareMode);
      }}
      disabled={props.disabled}
      itemComponent={(p) => (
        <Select.Item item={p.item}>
          <Select.ItemLabel>{p.item.rawValue.label}</Select.ItemLabel>
        </Select.Item>
      )}
    >
      <Select.Trigger class="h-9 w-40">
        <Select.Value<Opt>>{(s) => <span class="truncate">{s.selectedOption()?.label}</span>}</Select.Value>
        <span class="iconify mdi--chevron-down h-4 w-4 opacity-50" />
      </Select.Trigger>
      <Select.Content>
        <Select.Listbox />
      </Select.Content>
    </Select>
  );
}

export type PeerFlagPatch = Partial<
  Pick<TrustedPeer, "mouseEnabled" | "keyboardEnabled" | "clipboardEnabled" | "audioEnabled">
>;

/** Server-only switch control: edge / hotkey / both. Stored shape stays
    `ShareConditions.switchMode`; visibility splits only. */
export function SwitchModeSelect(props: {
  value: ShareSwitchMode;
  disabled: boolean;
  labels: { edge: string; hotkey: string; both: string };
  onPick: (m: ShareSwitchMode) => void;
}) {
  const modes = () =>
    [
      { value: "edge", label: props.labels.edge },
      { value: "hotkey", label: props.labels.hotkey },
      { value: "both", label: props.labels.both },
    ] as const;
  return (
    <div class="flex flex-wrap items-center gap-1">
      {modes().map((opt) => (
        <Button
          type="button"
          variant={props.value === opt.value ? "outline" : "ghost"}
          size="sm"
          class="h-7 px-2.5 text-xs"
          disabled={props.disabled}
          aria-pressed={props.value === opt.value}
          onClick={() => props.onPick(opt.value)}
        >
          {opt.label}
        </Button>
      ))}
    </div>
  );
}

/** Dial-address picker: one `ip:port` option per advertised candidate
    (host-first ranked, loopback hidden unless sole — see
    `peerDialCandidates`). Shown only when a peer advertises 2+ candidates;
    single-candidate peers keep the plain `ip:port` text. */
export function AddressSelect(props: {
  candidates: string[];
  value: string;
  port: number;
  disabled: boolean;
  label: string;
  onPick: (ip: string) => void;
}) {
  type AddrOpt = { ip: string; textValue: string };
  const opts = (): AddrOpt[] =>
    props.candidates.map((ip) => ({ ip, textValue: `${ip}:${props.port}` }));
  const cur = (): AddrOpt | undefined =>
    opts().find((o) => o.ip === props.value) ?? opts()[0];
  return (
    <Select<AddrOpt>
      options={opts()}
      optionValue="ip"
      optionTextValue="textValue"
      value={cur()}
      onChange={(o) => {
        if (o && o.ip !== props.value) props.onPick(o.ip);
      }}
      disabled={props.disabled}
      itemComponent={(p) => (
        <Select.Item item={p.item}>
          <Select.ItemLabel>{p.item.rawValue.textValue}</Select.ItemLabel>
        </Select.Item>
      )}
    >
      <Select.Trigger class="h-7 w-44 font-mono text-[11px]" aria-label={props.label}>
        <Select.Value<AddrOpt>>{(s) => <span class="truncate">{s.selectedOption()?.textValue ?? props.value}</span>}</Select.Value>
        <span class="iconify mdi--chevron-down h-4 w-4 opacity-50" />
      </Select.Trigger>
      <Select.Content>
        <Select.Listbox />
      </Select.Content>
    </Select>
  );
}

export type AudioDeviceOpt = { id: string; name: string; kind: string };

type DeviceOpt = AudioDeviceOpt & { textValue: string };

/** Capture-device picker (null = system default). Empty list hides itself. */
export function DeviceSelect(props: {
  devices: AudioDeviceOpt[];
  value: string | null;
  disabled: boolean;
  defaultLabel: string;
  onPick: (id: string | null) => void;
}) {
  const all = () => [
    { id: "", name: props.defaultLabel, kind: "", textValue: props.defaultLabel } as DeviceOpt,
    ...props.devices.map((d) => ({ ...d, textValue: `${d.name} (${d.kind})` }) as DeviceOpt),
  ];
  const cur = () => all().find((o) => o.id === (props.value ?? "")) ?? all()[0];
  return (
    <Select<DeviceOpt>
      options={all()}
      optionValue="id"
      optionTextValue="textValue"
      value={cur()}
      onChange={(o) => {
        if (o) props.onPick(o.id ? o.id : null);
      }}
      disabled={props.disabled}
      itemComponent={(p) => (
        <Select.Item item={p.item}>
          <Select.ItemLabel>{p.item.rawValue.name}</Select.ItemLabel>
        </Select.Item>
      )}
    >
      <Select.Trigger class="h-9 w-48">
        <Select.Value<DeviceOpt>>{(s) => <span class="truncate">{s.selectedOption()?.name ?? props.defaultLabel}</span>}</Select.Value>
        <span class="iconify mdi--chevron-down h-4 w-4 opacity-50" />
      </Select.Trigger>
      <Select.Content>
        <Select.Listbox />
      </Select.Content>
    </Select>
  );
}
/** Server audio-receive level: playback volume slider (0-100, persisted on
    commit) + mute toggle (un-muting restores the slider level). One block so
    `ServerSection` stays under the file budget. */
export function AudioReceiveLevel(props: {
  volume: number;
  muted: boolean;
  disabled: boolean;
  labels: { volume: string; volumeHint: string; mute: string; muteHint: string };
  onVolume: (v: number) => void;
  onMuted: (v: boolean) => void;
}) {
  return (
    <>
      <Row
        label={props.labels.volume}
        hint={props.labels.volumeHint}
        control={
          <div class="flex items-center gap-2">
            <input
              type="range"
              min={0}
              max={100}
              step={1}
              value={props.volume}
              disabled={props.disabled}
              aria-label={props.labels.volume}
              class="h-1.5 w-36 cursor-pointer appearance-none rounded-full bg-muted accent-primary disabled:cursor-not-allowed disabled:opacity-50"
              onChange={(e) => {
                const v = Number.parseInt(e.currentTarget.value, 10);
                if (!Number.isFinite(v)) return;
                props.onVolume(v);
              }}
            />
            <span class="w-10 shrink-0 text-right font-mono text-xs text-muted-foreground">
              {props.volume}%
            </span>
          </div>
        }
      />
      <Row
        label={props.labels.mute}
        hint={props.labels.muteHint}
        control={
          <Sw
            checked={props.muted}
            label={props.labels.mute}
            disabled={props.disabled}
            onChange={props.onMuted}
          />
        }
      />
    </>
  );
}
export function PeerFlags(props: {
  peer: TrustedPeer;
  disabled: boolean;
  labels: { mouse: string; keyboard: string; clipboard: string; audio: string };
  onFlag: (peerId: string, flags: PeerFlagPatch) => void;
}) {
  const p = () => props.peer;
  const items = () =>
    [
      { key: "mouseEnabled", label: props.labels.mouse, value: p().mouseEnabled },
      { key: "keyboardEnabled", label: props.labels.keyboard, value: p().keyboardEnabled },
      { key: "clipboardEnabled", label: props.labels.clipboard, value: p().clipboardEnabled },
      { key: "audioEnabled", label: props.labels.audio, value: p().audioEnabled },
    ] as const;
  return (
    <div class="flex flex-wrap items-center gap-4 pt-1 text-xs">
      {items().map((item) => (
        <label class="flex items-center gap-1.5 text-muted-foreground">
          <Sw
            checked={item.value}
            label={item.label}
            disabled={props.disabled}
            onChange={(v) => props.onFlag(p().id, { [item.key]: v } as PeerFlagPatch)}
          />
          {item.label}
        </label>
      ))}
    </div>
  );
}

/** Live horizontal 0-100% RMS audio signal meter bar. */
export function SignalLevelBar(props: { level: number; active: boolean; label: string }) {
  const clamped = () => Math.max(0, Math.min(100, Math.round(props.level)));
  return (
    <div class="flex items-center gap-2" aria-label={props.label}>
      <div class="h-2 w-24 overflow-hidden rounded-full bg-muted">
        <div
          class={
            props.active
              ? "h-full rounded-full bg-emerald-500 transition-[width] duration-150"
              : "h-full rounded-full bg-muted-foreground/40 transition-[width] duration-150"
          }
          style={{ width: `${clamped()}%` }}
        />
      </div>
      <span class="w-8 shrink-0 text-right font-mono text-[11px] text-muted-foreground">
        {clamped()}%
      </span>
    </div>
  );
}
