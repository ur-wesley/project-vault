import { describe, expect, it } from "vitest";

import {
  isLoopbackShareIp,
  peerAddresses,
  peerDialCandidates,
  shareIpRank,
  type PeerInfo,
} from "./share";

function peerWith(ip: string, addresses?: string[]): PeerInfo {
  return {
    id: "fp-aaa",
    hostname: "client-pc",
    ip,
    port: 51234,
    fingerprint: "fp-aaa",
    role: "lan",
    mouseEnabled: true,
    keyboardEnabled: true,
    clipboardEnabled: true,
    audioEnabled: true,
    layoutPosition: null,
    ...(addresses !== undefined ? { addresses } : {}),
  };
}

describe("share dial-address ranking", () => {
  it("ranks physical LAN first, 172.16/12 virtual adapters below, then Tailscale, public, link-local, loopback", () => {
    expect(shareIpRank("192.168.1.20")).toBe(0);
    expect(shareIpRank("10.0.0.5")).toBe(0);
    expect(shareIpRank("172.16.4.2")).toBe(1);
    expect(shareIpRank("172.32.0.1")).toBe(3);
    expect(shareIpRank("100.64.0.7")).toBe(2);
    expect(shareIpRank("100.127.9.9")).toBe(2);
    expect(shareIpRank("8.8.8.8")).toBe(3);
    expect(shareIpRank("169.254.10.20")).toBe(4);
    expect(shareIpRank("127.0.0.1")).toBe(5);
    expect(shareIpRank("::1")).toBe(5);
  });

  it("prefers physical 192.168/16 over virtual 172.24.x adapter", () => {
    const out = peerAddresses(peerWith("172.24.16.1", ["172.24.16.1", "192.168.1.20"]));
    expect(out[0]).toBe("192.168.1.20");
  });

  it("detects loopback targets", () => {
    expect(isLoopbackShareIp("127.0.0.1")).toBe(true);
    expect(isLoopbackShareIp("::1")).toBe(true);
    expect(isLoopbackShareIp("localhost")).toBe(true);
    expect(isLoopbackShareIp("192.168.1.20")).toBe(false);
    expect(isLoopbackShareIp("100.64.0.7")).toBe(false);
  });

  it("sorts candidates host-first and dedups", () => {
    const out = peerAddresses(
      peerWith("100.64.0.7", ["127.0.0.1", "100.64.0.7", "192.168.1.20", "192.168.1.20"]),
    );
    expect(out).toEqual(["192.168.1.20", "100.64.0.7", "127.0.0.1"]);
  });

  it("falls back to the current ip when addresses is missing (older backend)", () => {
    expect(peerAddresses(peerWith("192.168.1.20"))).toEqual(["192.168.1.20"]);
    expect(peerAddresses(null)).toEqual([]);
  });

  it("hides loopback unless it is the only candidate", () => {
    expect(peerDialCandidates(peerWith("192.168.1.20", ["192.168.1.20", "127.0.0.1"]))).toEqual([
      "192.168.1.20",
    ]);
    expect(peerDialCandidates(peerWith("127.0.0.1", ["127.0.0.1"]))).toEqual(["127.0.0.1"]);
    expect(peerDialCandidates(peerWith("100.64.0.7", ["100.64.0.7", "8.8.8.8"]))).toEqual([
      "100.64.0.7",
      "8.8.8.8",
    ]);
  });
});
