import { describe, expect, it } from "vitest";

import {
  findSharePeer,
  isSharePeerOnline,
  mergeSharePeers,
  shareFallbackPeer,
  sharePeerKey,
  shortFingerprint,
  type PeerInfo,
  type TrustedPeer,
} from "./share";

const statusPeer: PeerInfo = {
  id: "fp-aaa",
  hostname: "client-pc",
  ip: "192.168.1.20",
  port: 51234,
  fingerprint: "fp-aaa",
  role: "client",
  lastSeen: 1_000_000,
  discoveredAt: 999_000,
  mouseEnabled: true,
  keyboardEnabled: true,
  clipboardEnabled: true,
  audioEnabled: true,
  layoutPosition: "right",
};

const browseDup: PeerInfo = {
  ...statusPeer,
  lastSeen: 999_500,
  role: "lan",
};

const trustedOther: TrustedPeer = {
  id: "fp-bbb",
  fingerprint: "fp-bbb",
  hostname: "other-pc",
  ip: "192.168.1.21",
  port: 24800,
  mouseEnabled: true,
  keyboardEnabled: true,
  clipboardEnabled: true,
  audioEnabled: true,
  layoutPosition: "left",
};

describe("share status source-of-truth helpers", () => {
  it("keys peers by id+fingerprint", () => {
    expect(sharePeerKey(statusPeer)).toBe("fp-aaa::fp-aaa");
    expect(sharePeerKey({ id: "x", fingerprint: "" })).toBe("x::");
    expect(sharePeerKey(null)).toBe("");
  });

  it("merges status first, deduping by id+fingerprint", () => {
    const merged = mergeSharePeers([statusPeer], [trustedOther], [browseDup]);
    expect(merged).toHaveLength(2);
    // Status copy wins over the stale browse duplicate.
    expect(merged[0]).toEqual(statusPeer);
    expect(merged[1]).toEqual(trustedOther);
  });

  it("treats lastSeen under 10s as online", () => {
    expect(isSharePeerOnline(1_000_000, 1_009_999)).toBe(true);
    expect(isSharePeerOnline(1_000_000, 1_010_000)).toBe(false);
    expect(isSharePeerOnline(0, 1_000_000)).toBe(false);
    expect(isSharePeerOnline(null, 1_000_000)).toBe(false);
  });

  it("shortens fingerprints for the card", () => {
    expect(shortFingerprint("")).toBe("");
    expect(shortFingerprint("abc123")).toBe("abc123");
    expect(shortFingerprint("v2:sha256:abcdef1234567890")).toBe("v2:sha256:ab…");
  });

  it("finds the connected peer by id or fingerprint", () => {
    expect(findSharePeer("fp-aaa", [], [trustedOther], [browseDup])).toEqual(browseDup);
    expect(findSharePeer("fp-bbb", [statusPeer], [trustedOther], [])).toEqual(trustedOther);
    expect(findSharePeer("missing", [statusPeer], [], [])).toBeNull();
    expect(findSharePeer(null, [statusPeer], [], [])).toBeNull();
  });

  it("falls back to id+ip so the card never renders empty", () => {
    const fb = shareFallbackPeer("fp-zzz", "192.168.1.99");
    expect(fb.id).toBe("fp-zzz");
    expect(fb.ip).toBe("192.168.1.99");
    expect(findSharePeer("fp-zzz", [], [], [])).toBeNull();
  });
});
