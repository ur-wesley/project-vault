import { describe, expect, it } from "vitest";

import {
  filterShareWindows,
  shareWindowsOf,
  windowBlockEntry,
  windowDisplayName,
  type ShareWindow,
} from "./share";

const windows: ShareWindow[] = [
  { id: 7, title: "ELDEN RING", appName: "eldenring" },
  { id: 9, title: "main.rs - Visual Studio Code", appName: "Code" },
];

describe("share blocked-apps window helpers", () => {
  it("keeps titled windows, drops empty titles and non-records", () => {
    expect(
      shareWindowsOf([
        { id: 7, title: "ELDEN RING", appName: "eldenring", width: 1920, height: 1080, x: 0, y: 0 },
        { id: 8, title: "   ", appName: "hidden", width: 1, height: 1, x: 0, y: 0 },
        { id: 9, title: "main.rs - Visual Studio Code", appName: "", width: 800, height: 600, x: 0, y: 0 },
        null,
        "nope",
      ]),
    ).toEqual([
      { id: 7, title: "ELDEN RING", appName: "eldenring" },
      { id: 9, title: "main.rs - Visual Studio Code", appName: "" },
    ]);
  });

  it("rejects non-arrays", () => {
    expect(shareWindowsOf(null)).toEqual([]);
    expect(shareWindowsOf({})).toEqual([]);
  });

  it("prefers the app name as the stored entry, falls back to title", () => {
    expect(windowBlockEntry(windows[0])).toBe("eldenring");
    expect(windowBlockEntry({ id: 9, title: "main.rs - Visual Studio Code", appName: "" })).toBe(
      "main.rs - Visual Studio Code",
    );
  });

  it("labels windows with title and app name", () => {
    expect(windowDisplayName(windows[0])).toBe("ELDEN RING — eldenring");
    expect(windowDisplayName({ id: 1, title: "Untitled", appName: "" })).toBe("Untitled");
  });

  it("searches case-insensitively across title and app", () => {
    expect(filterShareWindows(windows, "elden")).toEqual([windows[0]]);
    expect(filterShareWindows(windows, "CODE")).toEqual([windows[1]]);
    expect(filterShareWindows(windows, "  ")).toEqual(windows);
    expect(filterShareWindows(windows, "spotify")).toEqual([]);
  });
});
