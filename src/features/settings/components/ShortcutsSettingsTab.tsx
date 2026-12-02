import {
  For,
  Show,
  createSignal,
  createResource,
  type Component,
} from "solid-js";
import { invoke } from "@tauri-apps/api/core";
import { Button } from "~/components/ui/button";
import { HotkeyRecorder } from "~/components/HotkeyRecorder";
import {
  DEFAULT_SHORTCUTS,
  SHORTCUT_ACTION_LABEL_KEYS,
  findShortcutConflicts,
  saveShortcutRegistry,
  isGlobalHotkeyAction,
  type ShortcutAction,
} from "~/lib/shortcut-registry";
import { useShortcuts } from "~/lib/shortcut-context";
import { useI18n } from "~/lib/i18n-context";
import { settingElementId } from "../lib/settings-index";

interface ShortcutsSettingsTabProps {
  t: (key: string) => string;
}

interface PluginCommandMetadata {
  id: string;
  title: string;
  scope: string;
  pluginId: string;
  locales?: any;
}

interface ShortcutRow {
  action: string;
  label: string;
  keys: string[];
  group: "app" | "hotkey";
}

export const ShortcutsSettingsTab: Component<ShortcutsSettingsTabProps> = (props) => {
  const shortcuts = useShortcuts();
  const { locale } = useI18n();
  const [busy, setBusy] = createSignal(false);

  const [pluginCommands] = createResource(async () => {
    try {
      return await invoke<PluginCommandMetadata[]>("list_plugin_commands");
    } catch {
      return [];
    }
  });

  const getPluginCommandLabel = (cmd: PluginCommandMetadata) => {
    const activeLocale = locale();
    const localMap = cmd.locales?.[activeLocale] || cmd.locales?.["en"];
    return localMap?.[`command.${cmd.id}`] || cmd.title;
  };

  const appRows = (): ShortcutRow[] => {
    const list: ShortcutRow[] = [];
    const knownAppActions: ShortcutAction[] = [
      "command-palette:open",
      "settings:open",
      "locations:open",
      "sidebar:toggle",
      "new-project:open",
      "notification-center:toggle",
      "project-tab:1",
      "project-tab:2",
      "project-tab:3",
      "project-tab:4",
      "project-tab:5",
      "project-tab:6",
      "project-tab:7",
      "project-tab:8",
      "project-tab:next",
      "project-tab:prev",
      "project-terminal:focus",
      "file:save",
      "file:save-all",
      "file:close-tab",
      "file:find",
      "file:goto-line",
      "file:format",
    ];
    for (const action of knownAppActions) {
      const labelKey = SHORTCUT_ACTION_LABEL_KEYS[action];
      list.push({
        action,
        label: labelKey ? (props.t(labelKey) ?? action) : action,
        keys: shortcuts.bindings()[action] ?? [],
        group: "app",
      });
    }
    return list;
  };

  const hotkeyRows = (): ShortcutRow[] => {
    const list: ShortcutRow[] = [];
    const all = shortcuts.bindings();

    const globalActions: ShortcutAction[] = [
      "screenshot:capture",
      "clipboard-history:open",
      "share:pause-toggle",
      "share:release",
    ];
    for (const action of globalActions) {
      const labelKey = SHORTCUT_ACTION_LABEL_KEYS[action];
      list.push({
        action,
        label: labelKey ? (props.t(labelKey) ?? action) : action,
        keys: all[action] ?? [],
        group: "hotkey",
      });
    }

    for (const action of Object.keys(all)) {
      if (!action.startsWith("plugin:")) continue;
      const labelKey = SHORTCUT_ACTION_LABEL_KEYS[action as ShortcutAction] ?? null;
      list.push({
        action,
        label: labelKey ? (props.t(labelKey) ?? action) : action,
        keys: all[action] ?? [],
        group: "hotkey",
      });
    }

    const cmds = pluginCommands() || [];
    for (const cmd of cmds) {
      const action = `plugin:${cmd.pluginId}:${cmd.id}`;
      if (all[action]) continue;
      list.push({
        action,
        label: getPluginCommandLabel(cmd),
        keys: [],
        group: "hotkey",
      });
    }

    return list;
  };

  /** Conflicting action ids per action (same binding, another action). */
  const conflicts = () => findShortcutConflicts(shortcuts.bindings());

  const conflictWarning = (row: ShortcutRow): string | null => {
    const others = conflicts()[row.action] ?? [];
    if (others.length === 0) return null;
    const names = others.map((action) => {
      const labelKey = SHORTCUT_ACTION_LABEL_KEYS[action as ShortcutAction];
      if (labelKey) return props.t(labelKey) ?? action;
      const cmds = pluginCommands() || [];
      const hit = cmds.find((c) => `plugin:${c.pluginId}:${c.id}` === action);
      if (hit) return getPluginCommandLabel(hit);
      return action;
    });
    return `${props.t("settings.shortcutsConflict")}: ${names.join(", ")}`;
  };

  const saveBinding = async (action: string, keys: string[]) => {
    setBusy(true);
    try {
      const next = { ...shortcuts.bindings(), [action]: keys };
      await saveShortcutRegistry(next);
      shortcuts.reload();
    } finally {
      setBusy(false);
    }
  };

  const resetAll = async () => {
    setBusy(true);
    try {
      const next: Record<string, string[]> = { ...shortcuts.bindings() };
      for (const action of Object.keys(next)) {
        if (isGlobalHotkeyAction(action)) {
          next[action] = DEFAULT_SHORTCUTS[action as ShortcutAction] ?? [];
        } else if (action in DEFAULT_SHORTCUTS) {
          next[action] = DEFAULT_SHORTCUTS[action as ShortcutAction] ?? [];
        } else {
          next[action] = [];
        }
      }
      await saveShortcutRegistry(next);
      shortcuts.reload();
    } finally {
      setBusy(false);
    }
  };

  const renderRow = (row: ShortcutRow) => (
    <div
      id={settingElementId(`shortcut-${row.action.replace(/:/g, "-")}`)}
      class="flex items-center justify-between gap-4 px-4 py-3 border-b last:border-b-0"
    >
      <span class="text-sm">{row.label}</span>
      <HotkeyRecorder
        keys={row.keys}
        busy={busy()}
        conflictWarning={conflictWarning(row)}
        noneLabel={props.t("settings.shortcutsNone")}
        pressKeysLabel={props.t("settings.shortcutsPressKeys")}
        clearHint={props.t("settings.shortcutsClearHint")}
        clearLabel={props.t("settings.shortcutsClear")}
        onSave={(keys) => void saveBinding(row.action, keys)}
        onRecordingChange={(rec) => shortcuts.setRecording(rec)}
      />
    </div>
  );

  return (
    <div class="space-y-6 animate-in fade-in duration-300">
      <div id={settingElementId("shortcuts-title")} class="flex items-center justify-between">
        <div>
          <h3 class="text-sm font-semibold">{props.t("settings.shortcutsTitle")}</h3>
          <p class="text-xs text-muted-foreground mt-1">
            {props.t("settings.shortcutsDescription")}
          </p>
        </div>
        <Button variant="outline" size="sm" disabled={busy()} onClick={() => void resetAll()}>
          {props.t("settings.shortcutsResetAll")}
        </Button>
      </div>

      <section id={settingElementId("shortcuts-app")} class="space-y-2">
        <header>
          <h4 class="text-xs font-semibold uppercase tracking-wider text-muted-foreground">
            {props.t("settings.shortcutsAppSection")}
          </h4>
        </header>
        <div class="rounded-md border">
          <For each={appRows()}>{(row) => renderRow(row)}</For>
        </div>
      </section>

      <section id={settingElementId("shortcuts-hotkey")} class="space-y-2">
        <header>
          <h4 class="text-xs font-semibold uppercase tracking-wider text-muted-foreground">
            {props.t("settings.shortcutsHotkeySection")}
          </h4>
          <p class="text-[10px] text-muted-foreground mt-0.5">
            {props.t("settings.shortcutsHotkeyDescription")}
          </p>
        </header>
        <div class="rounded-md border">
          <For each={hotkeyRows()}>{(row) => renderRow(row)}</For>
        </div>
      </section>
      <Show when={Object.keys(conflicts()).length > 0}>
        <p class="flex items-start gap-1.5 rounded-md border border-warning/30 bg-warning/10 px-2.5 py-1.5 text-[11px] text-warning">
          <span class="iconify mdi--alert-outline size-3.5 shrink-0 mt-px" aria-hidden="true" />
          {props.t("settings.shortcutsConflictHint")}
        </p>
      </Show>
    </div>
  );
};
