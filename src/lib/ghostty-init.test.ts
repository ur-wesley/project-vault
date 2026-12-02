import type { GhosttyCell } from "ghostty-web";
import { afterAll, beforeAll, describe, expect, it, vi } from "vitest";

import { createGhosttyInstance, TERMINAL_THEME } from "./ghostty-init";

const ANSI_THEME_KEYS = [
  "black",
  "red",
  "green",
  "yellow",
  "blue",
  "magenta",
  "cyan",
  "white",
  "brightBlack",
  "brightRed",
  "brightGreen",
  "brightYellow",
  "brightBlue",
  "brightMagenta",
  "brightCyan",
  "brightWhite",
] as const;

function parseHexRgb(hex: string | undefined): number {
  if (!hex || !hex.startsWith("#")) return 0;
  const parsed = Number.parseInt(hex.slice(1), 16);
  return Number.isNaN(parsed) ? 0 : parsed;
}

function cellFgHex(cell: GhosttyCell | undefined): string {
  if (!cell) return "";
  return (
    "#" +
    [cell.fg_r, cell.fg_g, cell.fg_b]
      .map((channel) => channel.toString(16).padStart(2, "0"))
      .join("")
  );
}

function buildWasmConfig() {
  return {
    scrollbackLimit: 10_000,
    fgColor: parseHexRgb(TERMINAL_THEME.foreground),
    bgColor: parseHexRgb(TERMINAL_THEME.background),
    cursorColor: parseHexRgb(TERMINAL_THEME.cursor),
    palette: ANSI_THEME_KEYS.map((key) => parseHexRgb(TERMINAL_THEME[key])),
  };
}

describe("ghostty-init TERMINAL_THEME & isolation", () => {
  beforeAll(() => {
    vi.stubGlobal("self", { location: "http://localhost/" });
  });

  afterAll(() => {
    vi.unstubAllGlobals();
  });

  it("defines non-zero 6-digit hex colors for all 16 ANSI palette slots", () => {
    for (const key of ANSI_THEME_KEYS) {
      const value = TERMINAL_THEME[key];
      expect(value).toMatch(/^#[0-9a-fA-F]{6}$/);
      expect(parseHexRgb(value)).toBeGreaterThan(0);
    }
  });

  it("renders all 16 ANSI colors and Nushell green_bold accurately without Tomorrow Night fallback", async () => {
    const ghostty = await createGhosttyInstance();
    const term = ghostty.createTerminal(80, 5, buildWasmConfig());

    try {
      let sequence = "";
      for (let i = 0; i < 8; i++) {
        sequence += `\x1b[0m\x1b[${30 + i}m${i}`;
      }
      for (let i = 0; i < 8; i++) {
        sequence += `\x1b[0m\x1b[${90 + i}m${i.toString(16)}`;
      }
      // Nushell green_bold (\x1b[1;32m) used for headers, row indices, closures, external args
      sequence += "\x1b[0m\x1b[1;32mN";

      term.write(sequence);
      term.update();

      const line = term.getLine(0);
      expect(line).not.toBeNull();

      for (let i = 0; i < ANSI_THEME_KEYS.length; i++) {
        const key = ANSI_THEME_KEYS[i];
        const expected = TERMINAL_THEME[key]?.toLowerCase();
        expect(cellFgHex(line?.[i])).toBe(expected);
      }

      // Verify green, green_bold, brightGreen, and yellow explicitly
      expect(cellFgHex(line?.[2])).toBe("#0dbc79");
      expect(cellFgHex(line?.[10])).toBe("#23d18b");
      expect(cellFgHex(line?.[3])).toBe("#e5e510");
      expect(cellFgHex(line?.[16])).toBe("#0dbc79");
    } finally {
      term.free();
    }
  });

  it("isolates WASM state across terminals so free() does not corrupt colors in subsequent terminals", async () => {
    const config = buildWasmConfig();

    const g1 = await createGhosttyInstance();
    const t1 = g1.createTerminal(80, 5, config);
    t1.write("\x1b[32mG\x1b[33mY\x1b[31mR");
    t1.update();
    const line1 = t1.getLine(0);
    expect(cellFgHex(line1?.[0])).toBe("#0dbc79");
    expect(cellFgHex(line1?.[1])).toBe("#e5e510");
    expect(cellFgHex(line1?.[2])).toBe("#cd3131");
    t1.free();

    const g2 = await createGhosttyInstance();
    const t2 = g2.createTerminal(80, 5, config);
    try {
      t2.write("\x1b[32mG\x1b[33mY\x1b[31mR");
      t2.update();
      const line2 = t2.getLine(0);
      expect(cellFgHex(line2?.[0])).toBe("#0dbc79");
      expect(cellFgHex(line2?.[1])).toBe("#e5e510");
      expect(cellFgHex(line2?.[2])).toBe("#cd3131");
    } finally {
      t2.free();
    }
  });
});
