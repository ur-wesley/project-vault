import { createEffect, on, Show, createSignal, type Component } from "solid-js";
import { useKeyDownList } from "@solid-primitives/keyboard";
import { formatShortcut, normalizeHotkeyKey } from "~/lib/shortcut-registry";

export type HotkeyRecorderProps = {
  /** Current binding (`[]` = unbound). */
  keys: string[];
  busy: boolean;
  /** Conflict warning text (shown under the button when idle). */
  conflictWarning?: string | null;
  noneLabel: string;
  pressKeysLabel: string;
  clearHint: string;
  clearLabel: string;
  onSave: (keys: string[]) => void;
  onRecordingChange?: (recording: boolean) => void;
};

/**
 * Press-keys hotkey recorder: click to record, release to save, `Esc`
 * cancels, `Backspace`/`Delete` clears. Same UX in the Shortcuts tab and
 * the Share pause/release rows.
 */
export const HotkeyRecorder: Component<HotkeyRecorderProps> = (props) => {
  const keysHeld = useKeyDownList();
  // eslint-disable-next-line no-unassigned-vars -- Solid ref pattern
  let recordingRef: HTMLDivElement | undefined;
  const [editing, setEditing] = createSignal(false);
  const [recordingKeys, setRecordingKeys] = createSignal<string[]>([]);
  const [peakKeys, setPeakKeys] = createSignal<string[]>([]);

  const start = () => {
    setEditing(true);
    setRecordingKeys([]);
    setPeakKeys([]);
    props.onRecordingChange?.(true);
  };

  const stop = () => {
    setEditing(false);
    setRecordingKeys([]);
    setPeakKeys([]);
    props.onRecordingChange?.(false);
  };

  const save = (keys: string[]) => {
    props.onSave(keys);
    stop();
  };

  createEffect(() => {
    if (editing()) {
      setTimeout(() => recordingRef?.focus(), 0);
    }
  });

  createEffect(
    on(keysHeld, (current, prev) => {
      if (!editing()) return;

      if (current.length > 0) {
        const normalized = current.map(normalizeHotkeyKey);
        setRecordingKeys(normalized);
        setPeakKeys((prevPeak) => {
          if (normalized.length > prevPeak.length) return normalized;
          return prevPeak;
        });
      } else if ((prev?.length ?? 0) > 0) {
        const final = peakKeys();
        if (final.length === 1 && final[0] === "Escape") {
          stop();
        } else if (final.length === 1 && (final[0] === "Backspace" || final[0] === "Delete")) {
          save([]);
        } else if (final.length > 0) {
          save(final);
        } else {
          stop();
        }
      }
    }),
  );

  return (
    <div class="flex flex-col items-end gap-1">
      <div class="flex items-center gap-1">
        <Show
          when={editing()}
          fallback={
            <>
              <button
                type="button"
                disabled={props.busy}
                class="flex h-8 min-w-[6rem] items-center justify-center rounded border bg-muted px-3 text-xs font-mono font-medium transition-colors hover:bg-muted/80 disabled:opacity-50"
                onClick={start}
              >
                {props.keys.length > 0 ? formatShortcut(props.keys) : props.noneLabel}
              </button>
              <Show when={props.keys.length > 0}>
                <button
                  type="button"
                  disabled={props.busy}
                  aria-label={props.clearLabel}
                  title={props.clearLabel}
                  class="flex h-8 w-8 items-center justify-center rounded border bg-transparent text-sm text-muted-foreground transition-colors hover:bg-muted hover:text-foreground disabled:opacity-50"
                  onClick={() => props.onSave([])}
                >
                  ×
                </button>
              </Show>
            </>
          }
        >
          <div
            ref={recordingRef}
            class="flex h-8 min-w-[6rem] items-center justify-center gap-2 rounded border border-primary bg-primary/5 px-3 text-xs font-mono font-medium text-primary animate-pulse outline-none"
            tabindex={0}
            onBlur={stop}
            title={props.clearHint}
          >
            {recordingKeys().length > 0
              ? formatShortcut(recordingKeys())
              : `${props.pressKeysLabel} · ${props.clearHint}`}
          </div>
        </Show>
      </div>
      <Show when={!editing() && props.conflictWarning}>
        {(warning) => (
          <p class="flex max-w-64 items-start gap-1 text-right text-[11px] text-warning">
            <span class="iconify mdi--alert-outline size-3.5 shrink-0" aria-hidden="true" />
            {warning()}
          </p>
        )}
      </Show>
    </div>
  );
};
