-- Never expose private prompt text through the public event stream.
CREATE TABLE deliveries (
    message TEXT PRIMARY KEY,
    agent TEXT NOT NULL,
    client TEXT,
    seq INTEGER NOT NULL REFERENCES events(seq) ON DELETE CASCADE,
    prompt_override TEXT,
    priority INTEGER NOT NULL,
    UNIQUE(agent, client)
);
CREATE INDEX deliveries_priority ON deliveries(priority);

-- Keep only the receipt once the input leaves the queue.
CREATE TRIGGER finish_delivery AFTER INSERT ON events
WHEN NEW.type IN ('agent.turn_started', 'agent.input_withdrawn')
BEGIN
    DELETE FROM deliveries WHERE message = json_extract(NEW.data, '$.message_id') AND client IS NULL;
    UPDATE deliveries SET prompt_override = NULL, priority = 0
        WHERE message = json_extract(NEW.data, '$.message_id') AND client IS NOT NULL;
END;
