import { describe, expect, it } from "vitest";

import {
  isShareClientActive,
  isShareServerActive,
  shareRoleOf,
} from "./share";

describe("shareRoleOf (role-first wizard)", () => {
  it("maps disabled or off to off", () => {
    expect(shareRoleOf("server", false)).toBe("off");
    expect(shareRoleOf("client", false)).toBe("off");
    expect(shareRoleOf("off", true)).toBe("off");
    expect(shareRoleOf("off", false)).toBe("off");
    expect(shareRoleOf("", true)).toBe("off");
    expect(shareRoleOf(null, true)).toBe("off");
  });

  it("maps enabled server/client to their role", () => {
    expect(shareRoleOf("server", true)).toBe("server");
    expect(shareRoleOf("client", true)).toBe("client");
  });

  it("is case- and whitespace-tolerant", () => {
    expect(shareRoleOf(" Server ", true)).toBe("server");
    expect(shareRoleOf("CLIENT", true)).toBe("client");
  });

  it("active helpers match the wizard role", () => {
    expect(isShareServerActive("server", true)).toBe(true);
    expect(isShareServerActive("server", false)).toBe(false);
    expect(isShareServerActive("client", true)).toBe(false);
    expect(isShareClientActive("client", true)).toBe(true);
    expect(isShareClientActive("client", false)).toBe(false);
    expect(isShareClientActive("server", true)).toBe(false);
  });
});
