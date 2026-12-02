import { Show, type Component } from "solid-js";
import { asString, isRecord } from "~/lib/guards";
import { Badge } from "~/components/ui/badge";
import { Button } from "~/components/ui/button";
import { formatRelativeTime } from "~/lib/format-date";
import {
  isSharePeerOnline,
  peerDisplayName,
  peerIp,
  peerLastSeen,
  shortFingerprint,
  type PeerInfo,
  type ShareHealth,
  type TrustedPeer,
} from "~/types/dto/share";

export type ConnectedPeer = PeerInfo | TrustedPeer;

/** Role label: `role` (browse/status) or `roleAtPair` (trusted). */
function peerRole(peer: ConnectedPeer): string {
  if (!isRecord(peer)) return "";
  const rec: Record<string, unknown> = peer;
  const role = asString(rec.role, "").trim();
  if (role) return role;
  const atPair = asString(rec.roleAtPair, "").trim();
  if (atPair) return atPair;
  return asString(rec.role_at_pair, "").trim();
}

/** Screen edge: status layout wins, trusted slot next, hint fallback. */
function peerEdge(
  peer: ConnectedPeer,
  layout: Record<string, string> | null | undefined,
  fallback: string,
): string {
  const fromLayout = layout?.[peer.id] ?? "";
  if (fromLayout) return fromLayout;
  if (!isRecord(peer)) return fallback;
  const slot = asString((peer as Record<string, unknown>).layoutPosition, "").trim();
  if (slot) return slot;
  return fallback;
}

/** `ip:port` line, falling back to the id when ip is unknown (mDNS miss). */
function peerIpPort(peer: ConnectedPeer): string {
  const ip = peerIp(peer) || peer.id;
  const port =
    isRecord(peer) && typeof (peer as Record<string, unknown>).port === "number"
      ? ((peer as Record<string, unknown>).port as number)
      : 0;
  if (port > 0) return `${ip}:${port}`;
  return ip;
}

/** Pinned source-of-truth card for the connected peer. Always rendered
    with a fallback (id+ip) while `activePeer` is set, so the control
    affordance never vanishes on an mDNS miss. */
export const ConnectedPeerCard: Component<{
  peer: ConnectedPeer;
  layout: Record<string, string> | null | undefined;
  edgeFallback: string;
  locale: string;
  enabled: boolean;
  busy: boolean;
  t: (k: string, a?: Record<string, unknown>) => string;
  onControl: (id: string) => void;
  onRelease: () => void;
  onTest: (id: string) => void;
  /** Edge-pin health block (issue 4): holder badge + lastPollMs, queueDepth,
      fail count and the applied-Enter ack flag. Optional so older callers
      keep working; omitted while live/local. */
  health?: ShareHealth | null;
}> = (props) => {
  const peer = () => props.peer;
  const seen = () => {
    const last = peerLastSeen(peer());
    return last > 0 ? last : null;
  };
  return (
    <div class="flex flex-col gap-1.5 rounded-md border border-emerald-500/30 bg-emerald-500/10 p-2.5">
      <div class="flex items-center justify-between gap-3">
        <div class="flex min-w-0 items-center gap-2">
          <span
            class={
              isSharePeerOnline(peerLastSeen(peer()))
                ? "size-2 shrink-0 rounded-full bg-emerald-500 animate-pulse"
                : "size-2 shrink-0 rounded-full bg-muted-foreground/40"
            }
            aria-hidden="true"
          />
          <div class="flex min-w-0 flex-col">
            <span class="truncate text-sm font-semibold">{peerDisplayName(peer()) || peer().id}</span>
            <span class="truncate font-mono text-[11px] text-muted-foreground">{peerIpPort(peer())}</span>
          </div>
        </div>
        <Badge variant="default" class="shrink-0 bg-emerald-500/15 text-emerald-500 border-emerald-500/20">
          connected now
        </Badge>
      </div>
      <Show when={props.health?.holder}>
        {(holder) => (
          <div class="flex flex-wrap items-center gap-1.5">
            <Badge variant="secondary" class="font-mono text-[10px]">
              holder {holder()}
            </Badge>
            <Show when={props.health?.ownership && props.health?.ownership !== "local"}>
              <Badge variant="outline" class="font-mono text-[10px]">
                {props.health?.ownership}
              </Badge>
            </Show>
            <Show when={props.health?.appliedEnter}>
              <Badge variant="outline" class="font-mono text-[10px] text-emerald-500 border-emerald-500/20">
                ack
              </Badge>
            </Show>
          </div>
        )}
      </Show>
      <div class="flex flex-wrap items-center gap-x-3 gap-y-1 font-mono text-[11px] text-muted-foreground">
        <Show when={(peer().fingerprint ?? "").trim()}>
          <span title={peer().fingerprint}>fp {shortFingerprint(peer().fingerprint)}</span>
        </Show>
        <Show when={peerRole(peer())}>
          <span>{peerRole(peer())}</span>
        </Show>
        <span>seen {formatRelativeTime(seen(), props.locale) ?? "—"}</span>
        <span>edge {peerEdge(peer(), props.layout, props.edgeFallback)}</span>
      </div>
      <Show when={props.health}>
        {(h) => (
          <div class="flex flex-wrap items-center gap-x-3 gap-y-1 font-mono text-[11px] text-muted-foreground">
            <span>poll {h().lastPollMs > 0 ? formatRelativeTime(h().lastPollMs, props.locale) ?? "—" : "never"}</span>
            <span>queue {h().queueDepth}</span>
            <span>fails {h().failCount}</span>
            <span>enter {h().appliedEnter ? "acked" : "pending"}</span>
          </div>
        )}
      </Show>
      <div class="flex flex-wrap items-center gap-2 pt-0.5">
        <Button
          type="button"
          variant="outline"
          size="sm"
          class="h-7 text-xs"
          disabled={props.busy || !props.enabled}
          title="Queue a control request — the client dials this server and picks it up (server never dials out)"
          onClick={() => props.onControl(peer().id)}
        >
          Request control
        </Button>
        <Button
          type="button"
          variant="outline"
          size="sm"
          class="h-7 text-xs"
          disabled={props.busy}
          onClick={() => props.onRelease()}
        >
          {props.t("settings.shareRelease")}
        </Button>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          class="h-7 text-xs"
          title="Queue Enter + nudge + A tap — the client pulls it on its next poll (server never dials out)"
          disabled={props.busy || !props.enabled}
          onClick={() => props.onTest(peer().id)}
        >
          Request test
        </Button>
      </div>
    </div>
  );
};
