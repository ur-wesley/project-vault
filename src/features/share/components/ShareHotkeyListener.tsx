import { onCleanup, type Component } from "solid-js";
import { useQueryClient } from "@tanstack/solid-query";
import { useEventHub } from "~/lib/event-hub-context";
import { queryKeys } from "~/services/query-keys";
import {
  shareGetStatus,
  shareReleaseControl,
  shareSetActivePeer,
  shareTogglePause,
} from "~/services/tauri/share";

/**
 * System-wide share hotkeys. The `share:pause-toggle` / `share:release`
 * bindings are registered via tauri-plugin-global-shortcut in
 * `shortcut-context`, so they fire even when the app is unfocused; the hub
 * redispatch lands here. Mounted once in `App` (not in the Share tab) so
 * the keys work while Settings is closed.
 */
export const ShareHotkeyListener: Component = () => {
  const hub = useEventHub();
  const qc = useQueryClient();

  const refresh = () => {
    void qc.invalidateQueries({ queryKey: queryKeys.shareStatus });
  };

  const onPauseToggle = () => {
    void (async () => {
      const r = await shareTogglePause();
      if (r.isErr()) {
        console.error("[share] pause toggle failed:", r.error);
        return;
      }
      refresh();
    })();
  };

  const onRelease = () => {
    void (async () => {
      // Client-side release dials Leave to the controller; servers (or an
      // idle client) drop outgoing control instead. Esc always releases via
      // the capture hook as well — this path covers the bindable key.
      const status = await shareGetStatus();
      if (status.isErr()) {
        console.error("[share] release failed:", status.error);
        return;
      }
      const mode = status.value.mode;
      const r =
        mode === "client" ? await shareReleaseControl() : await shareSetActivePeer(null);
      if (r.isErr()) console.error("[share] release failed:", r.error);
      else refresh();
    })();
  };

  const unsub = hub.on("shortcut:action", (payload) => {
    if (payload.action === "share:pause-toggle") onPauseToggle();
    else if (payload.action === "share:release") onRelease();
  });
  onCleanup(() => unsub());

  return null;
};
