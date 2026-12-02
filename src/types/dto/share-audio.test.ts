import { describe, expect, it } from "vitest";

import {
  audioDevicesOf,
  audioInputGainOf,
  audioMutedOf,
  audioOutputVolumeOf,
  audioStreamStateOf,
  clampShareGain,
  DEFAULT_AUDIO_CONFIG,
  normalizeAudioConfig,
} from "./share";

describe("share audio dto guards", () => {
  it("accepts a full stream snapshot", () => {
    expect(
      audioStreamStateOf({
        streaming: true,
        receiving: false,
        queueFrames: 6,
        lastError: null,
        captureSource: "wasapi-loopback+mic (cpal-input fallback)",
      }),
    ).toEqual({
      streaming: true,
      receiving: false,
      queueFrames: 6,
      lastError: "",
      captureSource: "wasapi-loopback+mic (cpal-input fallback)",
      outputVolume: 100,
      muted: false,
      inputGain: 100,
      txLevel: 0,
      rxLevel: 0,
      activeCaptureDevice: "",
      activeOutputDevice: "",
    });
  });

  it("round-trips playback level fields and meter/device fields with snake_case aliases", () => {
    expect(
      audioStreamStateOf({
        streaming: false,
        receiving: true,
        queueFrames: 2,
        lastError: "",
        captureSource: "cpal-input",
        outputVolume: 60,
        muted: true,
        inputGain: 80,
        tx_level: 42,
        rx_level: 77,
        active_capture_device: "Mic (48000 Hz)",
        active_output_device: "Speakers (48000 Hz)",
      }),
    ).toMatchObject({
      outputVolume: 60,
      muted: true,
      inputGain: 80,
      txLevel: 42,
      rxLevel: 77,
      activeCaptureDevice: "Mic (48000 Hz)",
      activeOutputDevice: "Speakers (48000 Hz)",
    });
    expect(
      audioStreamStateOf({
        streaming: false,
        receiving: true,
        queueFrames: 2,
        lastError: "",
        captureSource: "cpal-input",
        output_volume: 40,
        input_gain: 70,
      }),
    ).toMatchObject({ outputVolume: 40, muted: false, inputGain: 70 });
  });

  it("clamps gains and reads mixed-shape configs", () => {
    expect(clampShareGain(50, 100)).toBe(50);
    expect(clampShareGain(0, 100)).toBe(0);
    expect(clampShareGain(101, 100)).toBe(100);
    expect(clampShareGain(Number.NaN, 100)).toBe(100);
    expect(clampShareGain("loud", 100)).toBe(100);
    expect(audioOutputVolumeOf({ enabled: true, shareSystem: true, shareMic: false, outputVolume: 30 })).toBe(30);
    expect(audioOutputVolumeOf({ enabled: true, shareSystem: true, shareMic: false, output_volume: 20 })).toBe(20);
    expect(audioOutputVolumeOf(null)).toBe(100);
    expect(audioMutedOf({ enabled: true, shareSystem: true, shareMic: false, muted: true })).toBe(true);
    expect(audioMutedOf(null)).toBe(false);
    expect(audioInputGainOf({ enabled: true, shareSystem: true, shareMic: false, inputGain: 75 })).toBe(75);
    expect(audioInputGainOf(null)).toBe(100);
  });

  it("rejects non-records and wrong shapes", () => {
    expect(audioStreamStateOf(null)).toBeNull();
    expect(audioStreamStateOf([])).toBeNull();
    expect(audioStreamStateOf({ streaming: true })).toBeNull();
    expect(audioStreamStateOf({ streaming: "yes", receiving: false })).toBeNull();
  });

  it("normalizes device kinds, drops nameless entries", () => {
    expect(
      audioDevicesOf([
        { id: "WASAPI/Mic/in", name: "Mic", kind: "input" },
        { id: "WASAPI/Out/out", name: "Speakers", kind: "output" },
        { id: "WASAPI/Weird/out", name: "Weird", kind: "line" },
        { id: "", name: "", kind: "input" },
        null,
      ]),
    ).toEqual([
      { id: "WASAPI/Mic/in", name: "Mic", kind: "input" },
      { id: "WASAPI/Out/out", name: "Speakers", kind: "output" },
      { id: "WASAPI/Weird/out", name: "Weird", kind: "input" },
    ]);
  });

  it("rejects non-arrays for devices", () => {
    expect(audioDevicesOf(null)).toEqual([]);
    expect(audioDevicesOf({})).toEqual([]);
  });

  it("normalizes AudioConfig with Stereo 48 kHz 96 kbps defaults and preserves new fields", () => {
    expect(DEFAULT_AUDIO_CONFIG.sampleRate).toBe(48000);
    expect(DEFAULT_AUDIO_CONFIG.channels).toBe(2);
    expect(DEFAULT_AUDIO_CONFIG.bitrate).toBe(96000);
    expect(
      normalizeAudioConfig({
        enabled: true,
        shareSystem: true,
        shareMic: true,
        micMode: "pushtotalk",
        bitrate: 128000,
        channels: 2,
        systemDeviceId: "out-1",
        micDeviceId: "in-1",
        outputDeviceId: "out-2",
        bidirectional: true,
        autoStart: true,
        pttHotkey: "F13",
      }),
    ).toMatchObject({
      enabled: true,
      shareSystem: true,
      shareMic: true,
      micMode: "pushtotalk",
      sampleRate: 48000,
      channels: 2,
      bitrate: 128000,
      systemDeviceId: "out-1",
      micDeviceId: "in-1",
      outputDeviceId: "out-2",
      bidirectional: true,
      autoStart: true,
      pttHotkey: "F13",
    });
    expect(normalizeAudioConfig({ bitrate: 999999 }).bitrate).toBe(192000);
    expect(normalizeAudioConfig({ bitrate: 1000 }).bitrate).toBe(8000);
  });
});
