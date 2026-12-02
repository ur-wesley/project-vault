import { createEffect, createSignal, For, Show, type Component } from "solid-js";
import { Badge } from "~/components/ui/badge";
import { Button } from "~/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "~/components/ui/card";
import { TextField, TextFieldInput } from "~/components/ui/text-field";
import { TabsContent } from "~/components/ui/tabs";
import { settingElementId } from "~/features/settings/lib/settings-index";
import { peerDisplayName, shareModeMismatch, shareRoleOf, type ShareRole } from "~/types/dto/share";
import { useShareModel } from "../model/useShareModel";
import { PairingDialog } from "./PairingDialog";
import { RoleSelect } from "./RoleSelect";
import { ServerSection } from "./ServerSection";
import { ClientSection } from "./ClientSection";

/** Role-first wizard: Step 1 role pick (Server/Client/Off) then Continue
    into the per-role settings. Visibility splits only — `blocked_apps`
    and `AudioConfig` shapes are unchanged. Switching roles preserves
    pairing (backend keeps the trusted list; only the live control hold
    is cleared). */
export const ShareSettingsTab: Component<{ t: (k: string, a?: Record<string, unknown>) => string }> = (
  props,
) => {
  const t = (k: string, a?: Record<string, unknown>) => props.t(k, a);
  const m = useShareModel(t);
  const [synced, setSynced] = createSignal(false);
  const [step, setStep] = createSignal<"role" | "settings">("role");

  createEffect(() => {
    const s = m.statusQ.data;
    if (s && !synced()) {
      m.setDeviceName(s.deviceName ?? "");
      if (typeof s.port === "number" && s.port > 0) m.setPortInput(String(s.port));
      if (shareRoleOf(s.mode, s.enabled) !== "off") setStep("settings");
      setSynced(true);
    }
  });

  const status = () => m.statusQ.data;
  const enabled = () => status()?.enabled ?? false;
  const role = (): ShareRole => shareRoleOf(status()?.mode ?? "off", enabled());
  const perms = () => m.permissionsQ.data;
  const macAxMissing = () => perms()?.platform === "macos" && !perms()?.accessibilityGranted;
  const uipiBlocked = () => Boolean(status()?.uipiBlocked || status()?.uipi_blocked || perms()?.uipiBlocked);

  /** Same-mode warning: pairing requires one Server + one Client.
      Unknown peer mode (`""`) never warns. */
  const modeMismatch = () =>
    shareModeMismatch(status()?.mode ?? "", [
      ...(status()?.peers ?? []),
      ...(m.peersQ.data ?? []),
      ...(m.trustedQ.data ?? []),
    ]);

  const roleBadge = () => {
    const r = role();
    if (r === "server") return t("settings.shareRoleServer");
    if (r === "client") return t("settings.shareRoleClient");
    return t("settings.shareRoleOff");
  };

  return (
    <TabsContent value="share" class="outline-none animate-in fade-in duration-300">
      <div class="flex flex-col gap-4 pb-8">
        <Card id={settingElementId("share-role")}>
          <CardHeader class="pb-2">
            <div class="flex items-center gap-2">
              <span class="iconify mdi--share-variant size-5 text-primary" aria-hidden="true" />
              <CardTitle>{t("settings.shareTitle")}</CardTitle>
            </div>
            <CardDescription>{t("settings.shareDescription")}</CardDescription>
          </CardHeader>
          <CardContent class="flex flex-col gap-3">
            <Show when={step() === "role"}>
              <p class="text-xs text-muted-foreground">{t("settings.shareRoleHint")}</p>
              <RoleSelect
                value={role()}
                busy={m.busy()}
                t={t}
                onPick={(r) => void m.onPickRole(r)}
              />
              <div class="flex items-center justify-end gap-2 pt-1">
                <Button
                  type="button"
                  variant="default"
                  size="sm"
                  class="h-8"
                  disabled={m.busy()}
                  onClick={() => setStep("settings")}
                >
                  {t("settings.shareContinue")}
                </Button>
              </div>
            </Show>
            <Show when={step() === "settings"}>
              <div class="flex flex-wrap items-center gap-x-3 gap-y-2 py-1">
                <Badge variant="outline" class="gap-1.5">
                  <span class="iconify mdi--account-switch size-3.5 text-primary" aria-hidden="true" />
                  {roleBadge()}
                </Badge>
                <Show when={enabled() && (status()?.port ?? 0) > 0}>
                  <span class="font-mono text-[11px] text-muted-foreground">
                    {t("settings.sharePort", { port: status()?.port ?? 0 })}
                  </span>
                </Show>
                <span class="ml-auto flex items-center gap-2">
                  <Show when={enabled()} fallback={<Badge variant="secondary">{t("settings.shareOff")}</Badge>}>
                    <Badge variant="default" class="bg-emerald-500/15 text-emerald-500 border-emerald-500/20">
                      <span class="size-2 rounded-full bg-emerald-500 animate-pulse" />
                      {t("settings.shareOn")}
                    </Badge>
                  </Show>
                  <Button
                    type="button"
                    variant="ghost"
                    size="sm"
                    class="h-7 text-xs"
                    disabled={m.busy()}
                    onClick={() => setStep("role")}
                  >
                    {t("settings.shareChangeRole")}
                  </Button>
                </span>
              </div>
              <Show when={modeMismatch()}>
                {(mode) => (
                  <p class="flex items-start gap-1.5 rounded-md border border-warning/30 bg-warning/10 px-2.5 py-1.5 text-[11px] text-warning">
                    <span class="iconify mdi--alert-outline size-3.5 shrink-0 mt-px" aria-hidden="true" />
                    {t("settings.shareModeMismatch", { mode: mode() })}
                  </p>
                )}
              </Show>
              <Show when={macAxMissing()}>
                <p class="flex items-start gap-1.5 rounded-md border border-warning/30 bg-warning/10 px-2.5 py-1.5 text-[11px] text-warning">
                  <span class="iconify mdi--alert-outline size-3.5 shrink-0 mt-px" aria-hidden="true" />
                  {t("settings.shareMacAccessibilityWarning")}
                </p>
              </Show>
              <Show when={uipiBlocked()}>
                <p class="flex items-start gap-1.5 rounded-md border border-warning/30 bg-warning/10 px-2.5 py-1.5 text-[11px] text-warning">
                  <span class="iconify mdi--shield-alert-outline size-3.5 shrink-0 mt-px" aria-hidden="true" />
                  {t("settings.shareUipiBlockedWarning")}
                </p>
              </Show>
              <div class="flex flex-wrap items-end gap-2 py-1" id={settingElementId("share-status")}>
                <TextField value={m.deviceName()} onChange={m.setDeviceName} class="min-w-44 flex-1">
                  <TextFieldInput
                    type="text"
                    placeholder={t("settings.shareDeviceName")}
                    disabled={m.busy()}
                    class="h-9"
                  />
                </TextField>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  class="h-9"
                  disabled={m.busy()}
                  onClick={() => void m.onSaveDeviceName()}
                >
                  {t("common.save")}
                </Button>
                <TextField value={m.portInput()} onChange={m.setPortInput} class="w-28">
                  <TextFieldInput
                    type="number"
                    min={1}
                    max={65535}
                    aria-label={t("settings.sharePortLabel")}
                    placeholder={t("settings.sharePortPlaceholder")}
                    disabled={m.busy()}
                    class="h-9 font-mono text-xs"
                  />
                </TextField>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  class="h-9"
                  disabled={m.busy()}
                  onClick={() => void m.onSetPort()}
                >
                  {t("common.save")}
                </Button>
              </div>
            </Show>
          </CardContent>
        </Card>

        <Show when={step() === "settings" && role() === "server"}>
          <ServerSection m={m} t={t} />
        </Show>
        <Show when={step() === "settings" && role() === "client"}>
          <ClientSection m={m} t={t} />
        </Show>
        <Show when={step() === "settings" && role() === "off"}>
          <Card>
            <CardContent class="pt-4">
              <p class="rounded-md border border-border/40 bg-muted/30 px-2.5 py-1.5 text-xs text-muted-foreground">
                {t("settings.shareOffMessage")}
              </p>
              <Show when={(m.trustedQ.data ?? []).length > 0}>
                <div class="flex flex-col gap-2 pt-2">
                  <For each={m.trustedQ.data ?? []}>
                    {(peer) => (
                      <div class="flex items-center justify-between gap-3 rounded-md border border-border/40 bg-muted/30 p-2.5">
                        <div class="flex min-w-0 flex-col">
                          <span class="truncate text-sm font-medium">{peerDisplayName(peer)}</span>
                          <span class="truncate font-mono text-[11px] text-muted-foreground">{peer.ip}</span>
                        </div>
                        <Button
                          type="button"
                          variant="ghost"
                          size="sm"
                          class="h-7 shrink-0 text-xs text-destructive"
                          disabled={m.busy()}
                          onClick={() => void m.onUnpair(peer.id)}
                        >
                          {t("settings.shareUnpair")}
                        </Button>
                      </div>
                    )}
                  </For>
                </div>
              </Show>
            </CardContent>
          </Card>
        </Show>
      </div>
      <PairingDialog
        t={t}
        open={m.pairingOpen()}
        codes={m.pairingCodes()?.codes ?? []}
        busy={m.busy()}
        phase={m.pairingPhase()}
        statusText={m.pairingStatus()}
        mode={m.pairingRole() === "responder" ? "shower" : "picker"}
        onPick={(code) => void m.onPickCode(code)}
        onCancel={() => void m.onCancelPairing()}
      />
    </TabsContent>
  );
};
