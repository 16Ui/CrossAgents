-- Match EventKind::agent_id, including events whose subject is nested.
-- Virtual columns also index rows written before this migration.
ALTER TABLE events ADD COLUMN event_agent TEXT GENERATED ALWAYS AS (
    CASE
        WHEN type IN ('agent.created', 'agent.updated') THEN json_extract(data, '$.agent.id')
        WHEN type GLOB 'agent.*' OR type IN ('notice.recorded', 'notice.carried') THEN json_extract(data, '$.id')
        WHEN type = 'task.status_changed' THEN json_extract(data, '$.assignee')
        WHEN type = 'task.reviewer' THEN json_extract(data, '$.reviewer')
        WHEN type = 'task.rework_session' THEN json_extract(data, '$.agent')
        WHEN type = 'task.command' THEN json_extract(data, '$.by')
        WHEN type = 'task.rerouted' THEN json_extract(data, '$.to')
        WHEN type = 'task.handed_off' THEN json_extract(data, '$.handoff.to')
        WHEN type IN ('reminder.fired', 'watch.triggered') THEN json_extract(data, '$.owner')
        WHEN type IN ('note.written', 'issue.recorded') THEN json_extract(data, '$.author')
        WHEN type IN ('human.asked', 'human.answered') THEN json_extract(data, '$.item.from')
    END
) VIRTUAL;

ALTER TABLE events ADD COLUMN event_ref TEXT GENERATED ALWAYS AS (
    CASE
        WHEN type IN ('agent.tool_call', 'agent.tool_call_updated', 'agent.tool_output', 'agent.tool_detail')
            THEN json_extract(data, '$.tool_call_id')
        WHEN type IN ('agent.input', 'agent.input_updated', 'agent.input_withdrawn', 'agent.turn_started',
                      'agent.turn_completed', 'agent.turn_diff', 'agent.steered', 'agent.steer_read')
            THEN json_extract(data, '$.message_id')
    END
) VIRTUAL;

-- Same definition as Fold::slice_turns. Slim pages need only this bit.
ALTER TABLE events ADD COLUMN tool_payload INTEGER GENERATED ALWAYS AS (
    CASE type
        WHEN 'agent.tool_output' THEN json_extract(data, '$.text') <> ''
        WHEN 'agent.tool_detail' THEN json_extract(data, '$.detail.command') IS NOT NULL
            OR json_extract(data, '$.detail.output') <> ''
            OR json_extract(data, '$.detail.result') <> ''
            OR json_extract(data, '$.detail.error') <> ''
            OR json_array_length(data, '$.detail.changes') > 0
    END
) VIRTUAL;

CREATE INDEX events_agent_seq ON events(event_agent, seq, type, event_ref, tool_payload)
    WHERE event_agent IS NOT NULL;
CREATE INDEX events_agent_kind ON events(event_agent, type, event_ref, seq)
    WHERE event_agent IS NOT NULL;
