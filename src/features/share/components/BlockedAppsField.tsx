import { For, Show, type Component } from "solid-js";
import { Button } from "~/components/ui/button";
import {
  Combobox,
  ComboboxContent,
  ComboboxControl,
  ComboboxInput,
  ComboboxItem,
  ComboboxItemLabel,
  ComboboxTrigger,
} from "~/components/ui/combobox";
import { TextField, TextFieldInput } from "~/components/ui/text-field";
import type { ShareT } from "../model/useShareModel";

export type WindowOpt = { key: string; label: string; textValue: string; entry: string };

/** Server-only blocked-apps picker (combobox from active windows +
    manual entry). Stored shape stays `string[]`; visibility splits only. */
export const BlockedAppsField: Component<{
  t: ShareT;
  busy: boolean;
  windowsFetching: boolean;
  windowOpts: WindowOpt[];
  pickedOpt: WindowOpt | null;
  blockedList: string[];
  manualEntry: string;
  setManualEntry: (v: string) => void;
  onPickWindow: (entry: string) => void;
  onClearPicked: () => void;
  onRemoveEntry: (entry: string) => void;
  onAddManual: () => void;
  onRefreshWindows: () => void;
}> = (props) => {
  const t = (k: string, a?: Record<string, unknown>) => props.t(k, a);
  return (
    <div class="grid gap-2 py-1">
      <label class="text-[10px] font-bold uppercase tracking-widest text-muted-foreground">
        {t("settings.shareBlockedApps")}
      </label>
      <p class="text-[11px] text-muted-foreground">{t("settings.shareBlockedAppsHint")}</p>
      <div class="flex items-end gap-2">
        <Combobox<WindowOpt>
          options={props.windowOpts}
          optionValue="key"
          optionTextValue="textValue"
          value={props.pickedOpt}
          onChange={(opt) => {
            if (opt) {
              props.onPickWindow(opt.entry);
              props.onClearPicked();
            }
          }}
          disabled={props.busy}
          itemComponent={(p) => (
            <ComboboxItem item={p.item}>
              <ComboboxItemLabel>{p.item.rawValue.label}</ComboboxItemLabel>
            </ComboboxItem>
          )}
          class="flex-1"
        >
          <ComboboxControl>
            <ComboboxInput placeholder={t("settings.shareBlockedPick")} />
            <ComboboxTrigger />
          </ComboboxControl>
          <ComboboxContent />
        </Combobox>
        <Button
          type="button"
          variant="outline"
          size="sm"
          class="h-10 shrink-0"
          title={t("settings.shareBlockedRefresh")}
          disabled={props.busy || props.windowsFetching}
          onClick={() => props.onRefreshWindows()}
        >
          <span class="iconify mdi--refresh size-4" aria-hidden="true" />
        </Button>
      </div>
      <Show when={props.windowsFetching}>
        <p class="text-[11px] text-muted-foreground">{t("settings.shareBlockedLoading")}</p>
      </Show>
      <Show when={!props.windowsFetching && props.windowOpts.length === 0}>
        <p class="text-[11px] text-muted-foreground">{t("settings.shareBlockedEmpty")}</p>
      </Show>
      <Show when={props.blockedList.length > 0}>
        <div class="flex flex-wrap gap-1.5">
          <For each={props.blockedList}>
            {(entry) => (
              <span class="inline-flex max-w-full items-center gap-1 rounded-full border border-border/60 bg-muted/50 py-0.5 pl-2.5 pr-1 text-[11px]">
                <span class="max-w-48 truncate font-mono">{entry}</span>
                <button
                  type="button"
                  class="rounded-full p-0.5 text-muted-foreground hover:text-destructive"
                  title={t("settings.shareBlockedRemove")}
                  disabled={props.busy}
                  onClick={() => props.onRemoveEntry(entry)}
                >
                  <span class="iconify mdi--close size-3" aria-hidden="true" />
                </button>
              </span>
            )}
          </For>
        </div>
      </Show>
      <div class="flex items-end gap-2">
        <TextField value={props.manualEntry} onChange={props.setManualEntry} class="flex-1">
          <TextFieldInput
            type="text"
            placeholder={t("settings.shareBlockedManualPlaceholder")}
            disabled={props.busy}
            class="h-9 font-mono text-xs"
          />
        </TextField>
        <Button
          type="button"
          variant="outline"
          size="sm"
          class="h-9"
          disabled={props.busy || !props.manualEntry.trim()}
          onClick={() => props.onAddManual()}
        >
          {t("settings.shareBlockedAdd")}
        </Button>
      </div>
    </div>
  );
};
