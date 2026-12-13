// A session's conversation: `GET /v1/agents/{key}/transcript`, then the agent's live events
// folded in the same way the hub does (crates/hub/src/transcript.rs). Re-fetched when the
// event stream reconnects, so a gap heals itself.

import { useEffect, useMemo, useState } from "react";
import { TranscriptSync } from "../../shared/transcriptSync";
import type { Transcript } from "@bindings/Transcript";
import type { TranscriptItem } from "@bindings/TranscriptItem";
import type { TranscriptTurn } from "@bindings/TranscriptTurn";
import { noteDelivery } from "./activity";
import { api, errorText } from "./api";
import { onHubEvent, useConnectionStatus } from "./hub";
import { applyEvent } from "./lib/sessionEvents";
export { applyEvent };

export type { Transcript, TranscriptItem, TranscriptTurn };

export type SessionState = { transcript?: Transcript; error?: string; reload: () => void; earlier: () => void };

export function useSession(key: string): SessionState {
  const [transcript, setTranscript] = useState<Transcript>();
  const [error, setError] = useState<string>();
  const sync = useMemo(() => new TranscriptSync(applyEvent), [key]);
  const status = useConnectionStatus();
  const window = useMemo(() => ({ limit: 50 }), [key]);
  const reload = () => {
    const token = sync.begin();
    api.transcript(key, window.limit).then(
      (t) => {
        const next = sync.finish(token, t);
        if (sync.takeRefresh()) reload();
        if (!next) return;
        setTranscript(next);
        setError(undefined);
      },
      (err) => {
        if (!sync.isPending(token)) return;
        sync.finish(token);
        setError(errorText(err));
      },
    );
  };

  useEffect(() => {
    setTranscript(undefined);
    setError(undefined);
    const off = onHubEvent((event) => {
      if (!("data" in event) || !event.type.startsWith("agent.")) return;
      const data = event.data as { id?: string; agent?: { id: string } };
      if (sync.current && (data.id ?? data.agent?.id) !== sync.current.agent.id) return;
      const next = sync.push(event);
      if (sync.takeRefresh()) reload();
      if (next) setTranscript(next);
    });
    return () => {
      off();
      sync.begin(); // invalidate outstanding requests
    };
  }, [sync]);

  useEffect(() => {
    if (status === "connected" || !sync.current) reload();
  }, [sync, status]);

  // The one delivery state every "busy" in the app reads (docs/tasks/DELIVERY-AUDIT.md §1, §8
  // P1-4): the hub answers it from the inbox that admits messages.
  useEffect(() => {
    if (transcript) noteDelivery(transcript.agent.id, transcript.delivery);
  }, [transcript]);

  return { transcript: sync.current === transcript ? transcript : undefined, error, reload, earlier: () => { window.limit += 50; reload(); } };
}
