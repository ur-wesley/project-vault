// @vitest-environment happy-dom
// Reverse-arch role visibility: the server NEVER browses/dials clients.
// Server view must NOT show Rescan/browse, manual client-IP add, or the
// untrusted Connect list. The client keeps all three. Query browse gate
// (`shareShouldBrowsePeers`) allows mDNS browse for enabled clients only.
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen } from "@solidjs/testing-library";
import { ServerSection } from "./ServerSection";
import { ClientSection } from "./ClientSection";
import type { ShareModel } from "../model/useShareModel";
import {
  isShareClientActive,
  isShareServerActive,
  shareShouldBrowsePeers,
  type PeerInfo,
  type TrustedPeer,
} from "~/types/dto/share";

vi.mock("~/lib/shortcut-context", () => ({
  useShortcuts: () => ({
    bindings: () => ({}) as Record<string, string[]>,
    reload: vi.fn(),
    setRecording: vi.fn(),
  }),
}));

vi.mock("~/lib/i18n-context", () => ({
  useI18n: () => ({ localeCode: () => "en-US" }),
}));

const t = (k: string) => k;

const trustedPeer: TrustedPeer = {
  id: "fp-trusted",
  fingerprint: "fp-trusted",
  hostname: "paired-pc",
  ip: "192.168.1.21",
  port: 24800,
  mouseEnabled: true,
  keyboardEnabled: true,
  clipboardEnabled: true,
  audioEnabled: true,
  layoutPosition: "right",
};

const browsePeer: PeerInfo = {
  id: "fp-new",
  hostname: "new-pc",
  ip: "192.168.1.30",
  port: 51234,
  fingerprint: "fp-new",
  role: "lan",
  mouseEnabled: true,
  keyboardEnabled: true,
  clipboardEnabled: true,
  audioEnabled: true,
};

function serverModel(): ShareModel {
  return {
    busy: () => false,
    manualIp: () => "",
    setManualIp: vi.fn(),
    deviceName: () => "server-pc",
    setDeviceName: vi.fn(),
    portInput: () => "24800",
    setPortInput: vi.fn(),
    statusQ: {
      data: {
        enabled: true,
        mode: "server",
        port: 24800,
        deviceName: "server-pc",
        peers: [],
        fingerprint: "fp-server",
        serverRunning: true,
        activePeer: null,
        layout: null,
      },
    },
    peersQ: { data: [browsePeer] },
    trustedQ: { data: [trustedPeer] },
    conditionsQ: {
      data: {
        pauseOnFullscreen: false,
        fullscreenMode: "gamesonly",
        switchMode: "edge",
        blockedApps: [],
        clipboardEnabled: true,
        lockHotkey: "",
        swapCtrlCmd: false,
        port: 24800,
      },
    },
    audioQ: { data: null },
    audioStateQ: { data: null },
    audioDevicesQ: { data: [] },
    permissionsQ: {
      data: {
        accessibilityGranted: true,
        screenRecordingGranted: true,
        uipiBlocked: false,
        platform: "windows",
      },
    },
    windowsQ: { data: [], isFetching: false, refetch: vi.fn() },
    onToggleEnabled: vi.fn(),
    onSetMode: vi.fn(),
    onPickRole: vi.fn(),
    onSaveDeviceName: vi.fn(),
    onSetPort: vi.fn(),
    onDiscover: vi.fn(),
    onAddManual: vi.fn(),
    onStartPairing: vi.fn(),
    onPickCode: vi.fn(),
    onCancelPairing: vi.fn(),
    onUnpair: vi.fn(),
    onSaveConditions: vi.fn(),
    onSetLayout: vi.fn(),
    onSetPeerFlags: vi.fn(),
    onSetPeerAddress: vi.fn(),
    onSaveAudio: vi.fn(),
    onStartAudioStream: vi.fn(),
    onStopAudioStream: vi.fn(),
    onTestAudioOutput: vi.fn(),
    onControlPeer: vi.fn(),
    onReleaseControl: vi.fn(),
    onForwardTest: vi.fn(),
    onNudgeMouse: vi.fn(),
    onTogglePause: vi.fn(),
  } as unknown as ShareModel;
}

function clientModel(): ShareModel {
  const m = serverModel() as unknown as Record<string, unknown>;
  m.statusQ = {
    data: {
      enabled: true,
      mode: "client",
      port: 24800,
      deviceName: "client-pc",
      peers: [],
      fingerprint: "fp-client",
      serverRunning: false,
      activePeer: null,
      layout: null,
    },
  };
  return m as unknown as ShareModel;
}

describe("shareShouldBrowsePeers (reverse-arch mDNS gate)", () => {
  it("browses only as an enabled client", () => {
    expect(shareShouldBrowsePeers("client", true)).toBe(true);
    expect(shareShouldBrowsePeers("server", true)).toBe(false);
    expect(shareShouldBrowsePeers("client", false)).toBe(false);
    expect(shareShouldBrowsePeers("server", false)).toBe(false);
    expect(shareShouldBrowsePeers("off", true)).toBe(false);
    expect(shareShouldBrowsePeers("", true)).toBe(false);
    expect(shareShouldBrowsePeers(null, true)).toBe(false);
  });

  it("matches the isShareClientActive helper (never the server)", () => {
    expect(isShareClientActive("client", true)).toBe(true);
    expect(isShareClientActive("server", true)).toBe(false);
    expect(isShareServerActive("server", true)).toBe(true);
    expect(isShareServerActive("client", true)).toBe(false);
    expect(shareShouldBrowsePeers("server", true)).toBe(false);
  });
});

describe("ServerSection (reverse arch: never dials)", () => {
  afterEach(() => cleanup());

  it("shows no Rescan button", () => {
    render(() => <ServerSection m={serverModel()} t={t} />);
    expect(screen.queryByText("settings.shareRescan")).toBeNull();
  });

  it("shows no manual client-IP add", () => {
    render(() => <ServerSection m={serverModel()} t={t} />);
    expect(screen.queryByPlaceholderText("settings.shareManualIp")).toBeNull();
    expect(screen.queryByText("settings.shareAdd")).toBeNull();
  });

  it("shows no untrusted Connect list (browse peer hidden)", () => {
    render(() => <ServerSection m={serverModel()} t={t} />);
    expect(screen.queryByText("new-pc")).toBeNull();
    expect(screen.queryByText("settings.shareConnect")).toBeNull();
  });

  it("keeps the trusted/paired client with Request control/test", () => {
    render(() => <ServerSection m={serverModel()} t={t} />);
    expect(screen.getByText("paired-pc")).toBeTruthy();
    expect(screen.getByText("Request control")).toBeTruthy();
    expect(screen.getByText("Request test")).toBeTruthy();
  });
});

describe("ClientSection (dials servers)", () => {
  afterEach(() => cleanup());

  it("keeps Rescan, manual server add, and untrusted Connect", () => {
    render(() => <ClientSection m={clientModel()} t={t} />);
    expect(screen.getByText("settings.shareRescan")).toBeTruthy();
    expect(screen.getByPlaceholderText("settings.shareManualIp")).toBeTruthy();
    expect(screen.getByText("new-pc")).toBeTruthy();
    expect(screen.getByText("settings.shareConnect")).toBeTruthy();
  });

  it("shows no server-only layout/edge assignment and keeps client permissions", () => {
    render(() => <ClientSection m={clientModel()} t={t} />);
    expect(screen.queryByText("settings.shareSwitchMode")).toBeNull();
    expect(screen.queryByText("Request control")).toBeNull();
    expect(screen.queryByText("Request test")).toBeNull();
    expect(screen.getByText("settings.shareAllowMouse")).toBeTruthy();
    expect(screen.getByText("settings.shareAllowKeyboard")).toBeTruthy();
    expect(screen.getByText("settings.shareClipboardShare")).toBeTruthy();
  });
});
