import { createSignal, onCleanup, Show, type Component } from "solid-js";
import { sharePairingCancel, sharePairingCodes, sharePairingStatus } from "~/services/tauri/share";
import { stableErrorMessage } from "~/lib/invoke-error";
import { toast } from "solid-sonner";
import { PairingDialog } from "./PairingDialog";

/**
 * Global inbound-pairing watcher. Mounted once in `App` (not in the Share
 * settings tab) so the responder SHOWER dialog auto-opens even when
 * Settings is closed — single-Connect pairing: only the initiator clicks
 * Connect, the dialed device is woken by this 2 s poll while Share is
 * enabled. `useShareModel` no longer polls for inbound sessions.
 */
export const SharePairingHost: Component<{ t: (k: string, a?: Record<string, unknown>) => string }> = (props) => {
  const t = (k: string, a?: Record<string, unknown>) => props.t(k, a);
  const [open, setOpen] = createSignal(false);
  const [codes, setCodes] = createSignal<string[]>([]);
  const [sessionId, setSessionId] = createSignal<string | null>(null);
  const [phase, setPhase] = createSignal("show_single");
  const [statusText, setStatusText] = createSignal("");
  const [busy, setBusy] = createSignal(false);

  const timer = window.setInterval(() => {
    void (async () => {
      // While our own dialog is open its tab-local poll owns progress.
      if (open()) return;
      const r = await sharePairingStatus();
      if (r.isErr() || r.value.phase === "idle") return;
      const s = r.value;
      // Only auto-open inbound (responder) sessions: our own dial is
      // already shown by the Share tab's initiator dialog.
      if (s.role !== "responder") return;
      const sid = s.sessionId ?? s.session_id ?? "";
      if (!sid) return;
      setSessionId(sid);
      setCodes(s.codes);
      setPhase(s.phase);
      setStatusText(s.message);
      setOpen(true);
    })();
  }, 2000);
  onCleanup(() => window.clearInterval(timer));

  // Refresh the shower code while open (expiry sweep can rotate it).
  const refreshTimer = window.setInterval(() => {
    void (async () => {
      if (!open()) return;
      const id = sessionId() ?? undefined;
      const r = await sharePairingStatus(id);
      if (r.isErr()) return;
      const s = r.value;
      if (s.phase === "idle") {
        setOpen(false);
        setCodes([]);
        setSessionId(null);
        return;
      }
      setPhase(s.phase);
      setStatusText(s.message);
      if (s.codes.length > 0) setCodes(s.codes);
    })();
  }, 1000);
  onCleanup(() => window.clearInterval(refreshTimer));

  const onCancel = async () => {
    const r = await sharePairingCancel(sessionId() ?? undefined);
    if (r.isErr()) toast.error(stableErrorMessage(t as never, r.error));
    setOpen(false);
    setCodes([]);
    setSessionId(null);
  };

  const onPick = async (_code: string) => {
    // Shower side never taps; the picker drives acceptance. Refresh in
    // case the session already resolved to paired/expired.
    setBusy(true);
    try {
      const id = sessionId() ?? undefined;
      const r = await sharePairingCodes(id);
      if (r.isOk() && r.value.length > 0) setCodes(r.value);
    } finally {
      setBusy(false);
    }
  };

  return (
    <Show when={open()}>
      <PairingDialog
        t={t}
        open={open()}
        codes={codes()}
        busy={busy()}
        phase={phase()}
        statusText={statusText()}
        mode="shower"
        onPick={(c) => void onPick(c)}
        onCancel={() => void onCancel()}
      />
    </Show>
  );
};
