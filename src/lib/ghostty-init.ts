/**
 * Kept separate under the minimum-viable-module (~80-line) exception
 * (spec ghostty-web-review-fixes §P2-3 + §8 OQ-2 DECIDED keep separate):
 * distinct WASM-lifecycle responsibility — idempotent initPromise with
 * reset-on-catch so a retry reloads ghostty-vt.wasm — shared by 2 consumers
 * (TerminalHost + TaskStreamTerminal in task-stream-dialog). Stable, no
 * growth planned. Do NOT fold into terminal-repaint.ts (sizing/repaint
 * geometry) or terminal-links.ts, and do NOT pad artificially to 80 lines.
 */
import { Ghostty, type ITheme } from "ghostty-web";

/**
 * Shared terminal color theme with an explicit 16-color ANSI palette (VS Code Dark+).
 *
 * `ghostty-web` 0.4.0's `Terminal.buildWasmConfig()` passes `0` for omitted
 * palette entries, causing `ghostty-vt.wasm` to fall back to libghostty's
 * built-in Tomorrow Night palette (where ANSI green is olive `#b5bd68`).
 * Every palette entry must also be non-zero because `0x000000` is treated as
 * "use default", so `black` uses `#1e1e1e` rather than `#000000`.
 */
export const TERMINAL_THEME: Readonly<ITheme> = {
  background: "#111111",
  foreground: "#D4D4D4",
  cursor: "#FF5F5F",
  cursorAccent: "#111111",
  selectionBackground: "#D4D4D4",
  selectionForeground: "#111111",
  black: "#1e1e1e",
  red: "#cd3131",
  green: "#0dbc79",
  yellow: "#e5e510",
  blue: "#2472c8",
  magenta: "#bc3fbc",
  cyan: "#11a8cd",
  white: "#e5e5e5",
  brightBlack: "#666666",
  brightRed: "#f14c4c",
  brightGreen: "#23d18b",
  brightYellow: "#f5f543",
  brightBlue: "#3b8eea",
  brightMagenta: "#d670d6",
  brightCyan: "#29b8db",
  brightWhite: "#ffffff",
};

/**
 * Loads a dedicated Ghostty WASM instance for one `Terminal`.
 *
 * `ghostty-web` 0.4.0's shared WASM instance corrupts style/color slots in
 * newly created terminals after an earlier terminal calls `free()`. Isolating
 * each `Terminal` with its own `Ghostty` instance prevents cross-terminal color
 * corruption; `Terminal.dispose()` drops its reference so WASM memory is GC'd.
 * Calling `Ghostty.load()` with no arguments preserves the inline `data:` WASM
 * loader required under Tauri production `file://` builds.
 */
export function createGhosttyInstance(): Promise<Ghostty> {
  return Ghostty.load();
}
