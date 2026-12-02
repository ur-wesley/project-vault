import { describe, expect, it } from "vitest";

import {
  shareHealthOf,
  shareHolderOf,
  type ShareStatus,
} from "./share";

const base: ShareStatus = {
  enabled: true,
  mode: "server",
  port: 24800,
  deviceName: "vault-device",
  peers: [],
  fingerprint: "fp-local",
  serverRunning: true,
  activePeer: "peer-pc",
  layout: {},
};

describe("share edge-pin health (issue 4)", () => {
  it("resolves the holder from activePeer / controlled aliases", () => {
    expect(shareHolderOf(base)).toBe("peer-pc");
    expect(shareHolderOf({ ...base, activePeer: null, controlledBy: "srv-pc" })).toBe("srv-pc");
    expect(shareHolderOf({ ...base, activePeer: null, controlledBy: null })).toBeNull();
    expect(shareHolderOf(null)).toBeNull();
  });

  it("parses health fields with snake_case aliases and safe defaults", () => {
    const health = shareHealthOf({
      ...base,
      holder: "peer-pc",
      lastPollMs: 1_000,
      queueDepth: 3,
      failCount: 2,
      appliedEnter: true,
    });
    expect(health.holder).toBe("peer-pc");
    expect(health.lastPollMs).toBe(1_000);
    expect(health.queueDepth).toBe(3);
    expect(health.failCount).toBe(2);
    expect(health.appliedEnter).toBe(true);
  });

  it("falls back to holder + zero-healthy defaults when the backend omits health", () => {
    const health = shareHealthOf(base);
    expect(health.holder).toBe("peer-pc");
    expect(health.lastPollMs).toBe(0);
    expect(health.queueDepth).toBe(0);
    expect(health.failCount).toBe(0);
    expect(health.appliedEnter).toBe(false);
  });

  it("clamps negative / non-finite health numbers to zero-healthy", () => {
    const health = shareHealthOf({
      ...base,
      lastPollMs: -5,
      queueDepth: Number.NaN,
      failCount: Number.POSITIVE_INFINITY,
    } as unknown as ShareStatus);
    expect(health.lastPollMs).toBe(0);
    expect(health.queueDepth).toBe(0);
    expect(health.failCount).toBe(0);
  });
});
