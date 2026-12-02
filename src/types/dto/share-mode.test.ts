import { describe, expect, it } from "vitest";

import {
  peerShareMode,
  shareModeMismatch,
  type PeerInfo,
  type TrustedPeer,
} from "./share";

function statusPeer(overrides: Partial<PeerInfo> = {}): PeerInfo {
  return {
    id: "fp-aaa",
    hostname: "client-pc",
    ip: "192.168.1.20",
    port: 51234,
    fingerprint: "fp-aaa",
    role: "lan",
    mouseEnabled: true,
    keyboardEnabled: true,
    clipboardEnabled: true,
    audioEnabled: true,
    ...overrides,
  };
}

function trustedPeer(overrides: Partial<TrustedPeer> = {}): TrustedPeer {
  return {
    id: "fp-bbb",
    fingerprint: "fp-bbb",
    hostname: "other-pc",
    ip: "192.168.1.21",
    port: 24800,
    mouseEnabled: true,
    keyboardEnabled: true,
    clipboardEnabled: true,
    audioEnabled: true,
    ...overrides,
  };
}

describe("peerShareMode", () => {
  it("reads the wire peerMode first", () => {
    expect(peerShareMode(statusPeer({ peerMode: "server" }))).toBe("server");
    expect(peerShareMode(statusPeer({ peerMode: " Client " }))).toBe("client");
  });

  it("reads the peer_mode and mode aliases", () => {
    expect(peerShareMode(statusPeer({ peer_mode: "server" }))).toBe("server");
    expect(peerShareMode(statusPeer({ mode: "client" }))).toBe("client");
  });

  it("never treats role or roleAtPair as a mode", () => {
    // Discovery classifiers…
    for (const role of ["lan", "manual", "untrusted", "peer", "server", "client"]) {
      expect(peerShareMode(statusPeer({ role }))).toBe("");
    }
    // …and our own pair-time role must not leak in as the peer's mode.
    expect(peerShareMode(trustedPeer({ roleAtPair: "controller" }))).toBe("");
    expect(peerShareMode(trustedPeer({ role_at_pair: "controlled" }))).toBe("");
    expect(peerShareMode(null)).toBe("");
    expect(peerShareMode({})).toBe("");
  });
});

describe("shareModeMismatch", () => {
  it("stays quiet on a correct server+client pair", () => {
    expect(shareModeMismatch("client", [statusPeer({ peerMode: "server" })])).toBeNull();
    expect(shareModeMismatch("server", [statusPeer({ peerMode: "client" })])).toBeNull();
  });

  it("regression: client + own controlled pair-time role is not a conflict", () => {
    // The reported false positive: this PC is client, the paired PC is the
    // server, and roleAtPair only records that WE were controlled at pair
    // time — it must never fire the warning.
    expect(
      shareModeMismatch("client", [
        trustedPeer({ roleAtPair: "controlled", role_at_pair: "controlled" }),
      ]),
    ).toBeNull();
    expect(
      shareModeMismatch("server", [trustedPeer({ roleAtPair: "controller" })]),
    ).toBeNull();
  });

  it("warns on a true same-mode pair", () => {
    expect(shareModeMismatch("server", [statusPeer({ peerMode: "server" })])).toBe("server");
    expect(shareModeMismatch("client", [statusPeer({ peerMode: "client" })])).toBe("client");
    expect(shareModeMismatch("server", [trustedPeer({ peerMode: "server" })])).toBe("server");
  });

  it("never warns on unknown, missing, or inactive local modes", () => {
    expect(shareModeMismatch("client", [statusPeer({})])).toBeNull();
    expect(shareModeMismatch("client", [statusPeer({ peerMode: "" })])).toBeNull();
    expect(shareModeMismatch("client", [])).toBeNull();
    expect(shareModeMismatch("off", [statusPeer({ peerMode: "server" })])).toBeNull();
    expect(shareModeMismatch("", [statusPeer({ peerMode: "server" })])).toBeNull();
  });
});
