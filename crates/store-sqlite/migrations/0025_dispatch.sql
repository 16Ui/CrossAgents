-- A committed start is permission to dispatch, never proof of execution.
DROP TRIGGER finish_delivery;
ALTER TABLE deliveries ADD COLUMN state TEXT NOT NULL DEFAULT 'queued';
-- Preserve receipts created by 0023, including turns completed without a start.
UPDATE deliveries SET state=coalesce((
 SELECT CASE type WHEN 'agent.steered' THEN 'completed'
 WHEN 'agent.input_refused' THEN 'unknown'
 WHEN 'agent.turn_started' THEN 'unknown'
 WHEN 'agent.input_withdrawn' THEN 'withdrawn'
 ELSE CASE json_extract(data,'$.stop_reason') WHEN 'end_turn' THEN 'completed'
 WHEN 'cancelled' THEN 'cancelled' WHEN 'error' THEN 'failed' ELSE 'unknown' END END
 FROM events INDEXED BY events_agent_kind
 WHERE event_agent=deliveries.agent AND event_ref=deliveries.message
 AND type IN ('agent.steered','agent.input_refused','agent.turn_started','agent.input_withdrawn','agent.turn_completed')
 ORDER BY seq DESC LIMIT 1),'queued');
UPDATE deliveries SET priority=0,prompt_override=NULL WHERE state!='queued';
CREATE TRIGGER delivery_transition AFTER INSERT ON events
WHEN NEW.type IN ('agent.turn_started','agent.input_withdrawn','agent.turn_completed')
BEGIN
 UPDATE deliveries SET prompt_override=NULL, priority=0, state=CASE NEW.type
 WHEN 'agent.turn_started' THEN 'dispatching'
 WHEN 'agent.input_withdrawn' THEN 'withdrawn'
 ELSE CASE json_extract(NEW.data,'$.stop_reason')
 WHEN 'end_turn' THEN 'completed' WHEN 'cancelled' THEN 'cancelled'
 WHEN 'error' THEN 'failed' ELSE 'unknown' END END
 WHERE message=json_extract(NEW.data,'$.message_id')
 AND (NEW.type!='agent.turn_started' OR state='queued');
END;
CREATE TABLE steer_intents (
 message TEXT PRIMARY KEY, agent TEXT NOT NULL, client TEXT, UNIQUE(agent,client)
);
