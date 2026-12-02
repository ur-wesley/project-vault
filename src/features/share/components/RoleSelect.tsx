import { For, type Component } from "solid-js";
import { cn } from "~/lib/utils";
import type { ShareRole } from "~/types/dto/share";

export type RoleSelectT = (k: string, a?: Record<string, unknown>) => string;

/** Step 1 of the role-first wizard: Server (controller) / Client
    (controlled) / Off. Presentational only — the parent persists via
    `onPick` (`share_set_mode`, pairing preserved). */
export const RoleSelect: Component<{
  value: ShareRole;
  busy: boolean;
  t: RoleSelectT;
  onPick: (r: ShareRole) => void;
}> = (props) => {
  const opts = () =>
    [
      {
        value: "server",
        icon: "iconify mdi--monitor-share",
        label: props.t("settings.shareRoleServer"),
        hint: props.t("settings.shareRoleServerHint"),
      },
      {
        value: "client",
        icon: "iconify mdi--remote-desktop",
        label: props.t("settings.shareRoleClient"),
        hint: props.t("settings.shareRoleClientHint"),
      },
      {
        value: "off",
        icon: "iconify mdi--power",
        label: props.t("settings.shareRoleOff"),
        hint: props.t("settings.shareRoleOffHint"),
      },
    ] as const;
  return (
    <div class="grid gap-2 sm:grid-cols-3" role="radiogroup" aria-label={props.t("settings.shareRoleTitle")}>
      <For each={opts()}>
        {(opt) => (
          <button
            type="button"
            role="radio"
            aria-checked={props.value === opt.value}
            disabled={props.busy}
            onClick={() => props.onPick(opt.value)}
            class={cn(
              "flex flex-col items-start gap-1.5 rounded-md border p-3 text-left transition-colors",
              "hover:bg-muted/50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring",
              props.value === opt.value
                ? "border-primary/60 bg-primary/5"
                : "border-border/40 bg-muted/30",
            )}
          >
            <span class={cn(opt.icon, "size-5 text-primary")} aria-hidden="true" />
            <span class="text-sm font-semibold">{opt.label}</span>
            <span class="text-[11px] leading-snug text-muted-foreground">{opt.hint}</span>
          </button>
        )}
      </For>
    </div>
  );
};
