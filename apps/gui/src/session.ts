// A session's conversation: `GET /v1/agents/{key}/transcript`, then the agent's live events
// folded in the same way the hub does (crates/hub/src/transcript.rs). Re-fetched when the
// event stream reconnects, so a gap heals itself.

import { useCallback, useEffect, useSyncExternalStore } from "react";
import type { Transcript } from "@bindings/Transcript";
import type { TranscriptItem } from "@bindings/TranscriptItem";
import type { TranscriptTurn } from "@bindings/TranscriptTurn";
import { noteDelivery } from "./activity";
import { sessions, useConnectionStatus } from "./hub";
import { applyEvent } from "./lib/sessionEvents";
export { applyEvent };

export type { Transcript, TranscriptItem, TranscriptTurn };

export type SessionState = { transcript?: Transcript; error?: string; reload: () => void; earlier: () => void; loadingEarlier?: boolean };

export function useSession(key: string): SessionState {
  const subscribe = useCallback((notify: () => void) => sessions.subscribe(key, notify), [key]);
  const { transcript, error, loadingEarlier } = useSyncExternalStore(subscribe, () => sessions.snapshot(key)) ?? {};
  const status = useConnectionStatus();
  const reload = useCallback(() => sessions.reload(key), [key]);
  const earlier = useCallback(() => sessions.earlier(key), [key]);

  // The one delivery state every "busy" in the app reads (docs/tasks/DELIVERY-AUDIT.md §1, §8
  // P1-4): the hub answers it from the inbox that admits messages.
  useEffect(() => {
    if (transcript) noteDelivery(transcript.agent.id, transcript.delivery);
  }, [transcript]);

  return { transcript, error: error ?? (status.startsWith("offline") ? status : undefined), reload, earlier, loadingEarlier };
}
