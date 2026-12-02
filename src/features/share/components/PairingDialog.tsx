import { For, Show, type Component } from "solid-js";
import { Button } from "~/components/ui/button";
import { DialogShell } from "~/components/DialogShell";

export type PairingDialogProps = Readonly<{
  t: (key: string, args?: Record<string, unknown>) => string;
  open: boolean;
  codes: string[];
  busy: boolean;
  phase: string;
  statusText: string;
  /** Asymmetric mode: `shower` displays one code read-only, `picker`
      taps 1-of-3. Defaults to `picker` for back-compat. */
  mode?: "picker" | "shower";
  onPick: (code: string) => void;
  onCancel: () => void;
}>;

const STEPS = ["connecting", "show", "verifying"] as const;

function stepFor(phase: string): (typeof STEPS)[number] {
  // Legacy `show_codes` (old backend) maps to the middle step on both sides.
  if (phase === "connecting") return "connecting";
  if (phase === "verifying" || phase === "waiting_pick") return "verifying";
  return "show";
}

const StepIcon: Component<{ done: boolean; spinning: boolean }> = (props) => {
  if (props.done) return <span class="iconify mdi--check size-3.5" />;
  if (props.spinning) return <span class="iconify mdi--loading mdi-spin size-3.5" />;
  return <span class="size-1.5 rounded-full bg-current" />;
};

export const PairingDialog: Component<PairingDialogProps> = (props) => {
  const mode = () => (props.mode === "shower" ? "shower" : "picker");
  const step = () => stepFor(props.phase);
  const stepIndex = () => STEPS.indexOf(step());
  const stepTone = (i: number) => {
    if (i === stepIndex()) return "bg-primary/15 font-semibold text-foreground";
    if (i < stepIndex()) return "text-muted-foreground";
    return "text-muted-foreground/60";
  };
  const stepLabel = (s: string) => {
    if (s === "connecting") return props.t("settings.sharePairingConnecting");
    if (s === "verifying") return props.t("settings.sharePairingVerifying");
    return mode() === "shower"
      ? props.t("settings.sharePairingShowCode")
      : props.t("settings.sharePairingPickCode");
  };

  return (
    <DialogShell
      open={props.open}
      onClose={props.onCancel}
      title={props.t("settings.sharePairingTitle")}
      footer={
        <Button type="button" variant="outline" disabled={props.busy} onClick={props.onCancel}>
          {props.t("common.cancel")}
        </Button>
      }
    >
      <div class="flex flex-col gap-4 py-2">
        <ol class="flex items-center gap-1 text-[11px]">
          <For each={STEPS}>
            {(s, i) => (
              <>
                <li class={`flex items-center gap-1.5 rounded-full px-2 py-1 ${stepTone(i())}`}>
                  <StepIcon done={i() < stepIndex()} spinning={i() === stepIndex() && step() !== "show"} />
                  {stepLabel(s)}
                </li>
                <Show when={i() < STEPS.length - 1}>
                  <span class="h-px w-3 shrink-0 bg-border" aria-hidden="true" />
                </Show>
              </>
            )}
          </For>
        </ol>
        <Show when={props.statusText}>
          <p class="text-sm text-muted-foreground">{props.statusText}</p>
        </Show>
        <Show when={props.codes.length === 0}>
          <div class="flex items-center justify-center gap-2 py-6 text-sm text-muted-foreground">
            <span class="iconify mdi--loading mdi-spin size-5" />
            {props.t("settings.sharePairingConnecting")}
          </div>
        </Show>
        {/* SHOWER: one code, large, read-only + waiting spinner. No buttons. */}
        <Show when={props.codes.length > 0 && mode() === "shower"}>
          <p class="text-sm text-muted-foreground">{props.t("settings.sharePairingShowHint")}</p>
          <div class="flex flex-col items-center gap-3 py-2">
            <div class="rounded-xl border border-primary/40 bg-primary/10 px-10 py-7 font-mono text-4xl font-bold tracking-widest text-foreground select-all">
              {props.codes[0]}
            </div>
            <div class="flex items-center gap-2 text-sm text-muted-foreground">
              <span class="iconify mdi--loading mdi-spin size-4" />
              {props.t("settings.sharePairingWaitingPick")}
            </div>
          </div>
        </Show>
        {/* PICKER: 3 options as buttons; the true one is not flagged. */}
        <Show when={props.codes.length > 0 && mode() === "picker"}>
          <p class="text-sm text-muted-foreground">{props.t("settings.sharePairingHint")}</p>
          <div class="grid grid-cols-1 gap-2 sm:grid-cols-3">
            <For each={props.codes}>
              {(code) => (
                <button
                  type="button"
                  disabled={props.busy}
                  onClick={() => props.onPick(code)}
                  class="rounded-lg border border-primary/40 bg-primary/10 px-4 py-5 font-mono text-xl font-bold tracking-widest text-foreground transition-colors hover:bg-primary/20 disabled:opacity-50"
                >
                  {code}
                </button>
              )}
            </For>
          </div>
        </Show>
      </div>
    </DialogShell>
  );
};
