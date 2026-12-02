import { describe, expect, it } from "vitest";

import {
  DEFAULT_SHORTCUTS,
  findShortcutConflicts,
  isGlobalHotkeyAction,
  normalizeShortcut,
} from "./shortcut-registry";

describe("share pause hotkey registry", () => {
  it("defaults pause to Ctrl+Alt+P and leaves release unbound (Esc always releases)", () => {
    expect(DEFAULT_SHORTCUTS["share:pause-toggle"]).toEqual(["Control", "Alt", "p"]);
    expect(DEFAULT_SHORTCUTS["share:release"]).toEqual([]);
  });

  it("registers both share actions as system-wide hotkeys", () => {
    expect(isGlobalHotkeyAction("share:pause-toggle")).toBe(true);
    expect(isGlobalHotkeyAction("share:release")).toBe(true);
  });

  it("normalizes case for comparison", () => {
    expect(normalizeShortcut(["Control", "Alt", "P"])).toBe("control+alt+p");
  });

  it("reports colliding actions and ignores unbound ones", () => {
    const conflicts = findShortcutConflicts({
      "share:pause-toggle": ["Control", "Alt", "p"],
      "screenshot:capture": ["Control", "Alt", "P"],
      "share:release": [],
      "file:save": ["Control", "s"],
    });
    expect(conflicts["share:pause-toggle"]).toEqual(["screenshot:capture"]);
    expect(conflicts["screenshot:capture"]).toEqual(["share:pause-toggle"]);
    expect(conflicts["share:release"]).toBeUndefined();
    expect(conflicts["file:save"]).toBeUndefined();
  });

  it("flags the pre-existing screenshot/save-all default overlap, nothing else", () => {
    // Both ship as Ctrl+Shift+S upstream; the conflict warning surfaces it
    // instead of silently double-firing.
    expect(findShortcutConflicts({ ...DEFAULT_SHORTCUTS })).toEqual({
      "screenshot:capture": ["file:save-all"],
      "file:save-all": ["screenshot:capture"],
    });
  });
});
