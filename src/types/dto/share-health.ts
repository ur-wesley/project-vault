import { asString, isRecord } from "~/lib/guards";
import type { ShareStatus } from "./share";

/** Edge-pin holder (issue 4): `holder` when present, else `activePeer` /
    `controlledBy` aliases, else null while live/local. */
export function shareHolderOf(status: ShareStatus | unknown): string | null {
  if (!isRecord(status)) return null;
  const direct = asString(status.holder, "").trim();
  if (direct.length > 0) return direct;
  for (const key of ["activePeer", "controlledBy", "controlled_by", "controllerId", "controller_id", "connectedPeerId"] as const) {
    const v = asString(status[key], "").trim();
    if (v.length > 0) return v;
  }
  return null;
}

export type ShareHealth = {
  holder: string | null;
  ownership: string;
  lastPollMs: number;
  queueDepth: number;
  failCount: number;
  appliedEnter: boolean;
};

function shareHealthNum(raw: unknown): number {
  if (typeof raw !== "number" || !Number.isFinite(raw)) return 0;
  const n = Math.floor(raw);
  return n < 0 ? 0 : n;
}

/** Health block for the Connected-now card (issue 4): holder badge plus
    `lastPollMs`, `queueDepth`, `failCount` and the `appliedEnter` ack flag.
    Zero-healthy defaults when the backend omits a field (older builds);
    camelCase + snake_case aliases. */
export function shareHealthOf(status: ShareStatus | unknown): ShareHealth {
  if (!isRecord(status)) {
    return { holder: null, ownership: "local", lastPollMs: 0, queueDepth: 0, failCount: 0, appliedEnter: false };
  }
  const rec: Record<string, unknown> = status;
  const ownership = asString(rec.ownership, "local").trim().toLowerCase() || "local";
  const lastRaw = typeof rec.lastPollMs === "number" ? rec.lastPollMs : rec.last_poll_ms;
  const queueRaw = typeof rec.queueDepth === "number" ? rec.queueDepth : rec.queue_depth;
  const failRaw = typeof rec.failCount === "number" ? rec.failCount : rec.fail_count;
  const appliedRaw = rec.appliedEnter ?? rec.applied_enter;
  return {
    holder: shareHolderOf(status),
    ownership,
    lastPollMs: shareHealthNum(lastRaw),
    queueDepth: shareHealthNum(queueRaw),
    failCount: shareHealthNum(failRaw),
    appliedEnter: appliedRaw === true,
  };
}
