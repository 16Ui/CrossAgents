-- Derived only. To rebuild in a write transaction, clear the four history
-- tables and replay the ordered history_feed INSERT below.
CREATE TABLE history_turns (
 seq INTEGER PRIMARY KEY REFERENCES events(seq) ON DELETE CASCADE,
 agent TEXT NOT NULL, message TEXT NOT NULL, ordinal INTEGER NOT NULL,
 UNIQUE(agent,ordinal), UNIQUE(agent,message)
);
CREATE INDEX history_head ON history_turns(agent,seq);
CREATE TABLE history_cursor(agent TEXT PRIMARY KEY, running INTEGER, latest INTEGER);
CREATE TABLE history_links(seq INTEGER PRIMARY KEY REFERENCES events(seq) ON DELETE CASCADE, owner INTEGER);
CREATE INDEX history_owner ON history_links(owner,seq);
CREATE TABLE history_tools(agent TEXT, tool TEXT, owner INTEGER, PRIMARY KEY(agent,tool)) WITHOUT ROWID;
CREATE VIEW history_feed AS SELECT seq,event_agent AS agent,type,event_ref AS ref FROM events;
CREATE TRIGGER history_project INSTEAD OF INSERT ON history_feed BEGIN
 INSERT OR IGNORE INTO history_turns
 SELECT NEW.seq,NEW.agent,NEW.ref,COALESCE((SELECT ordinal FROM history_turns WHERE agent=NEW.agent ORDER BY ordinal DESC LIMIT 1),0)+1
 WHERE NEW.type='agent.input';
 INSERT INTO history_cursor(agent,running,latest)
 SELECT NEW.agent,seq,seq FROM history_turns
 WHERE NEW.type='agent.turn_started' AND agent=NEW.agent AND message=NEW.ref
 ON CONFLICT(agent) DO UPDATE SET running=excluded.running, latest=max(latest,excluded.latest);
 UPDATE history_cursor SET running=NULL WHERE NEW.type='agent.turn_completed' AND agent=NEW.agent
 AND running=(SELECT seq FROM history_turns WHERE agent=NEW.agent AND message=NEW.ref);

 INSERT INTO history_links(seq,owner)
 SELECT NEW.seq,CASE
 WHEN NEW.type IN ('agent.input','agent.input_updated','agent.input_withdrawn','agent.turn_started','agent.turn_completed')
 OR (NEW.type='agent.turn_diff' AND NEW.ref IS NOT NULL)
 THEN (SELECT seq FROM history_turns WHERE agent=NEW.agent AND message=NEW.ref)
 WHEN NEW.type IN ('agent.tool_output','agent.tool_detail','agent.tool_call_updated')
 THEN (SELECT owner FROM history_tools WHERE agent=NEW.agent AND tool=NEW.ref)
 ELSE (SELECT coalesce(running,latest) FROM history_cursor WHERE agent=NEW.agent) END
 WHERE NEW.type NOT IN ('agent.context','agent.usage','agent.exited','agent.model_changed','agent.steer_read');
 INSERT INTO history_tools SELECT NEW.agent,NEW.ref,owner FROM history_links
 WHERE NEW.type='agent.tool_call' AND seq=NEW.seq AND owner IS NOT NULL
 ON CONFLICT(agent,tool) DO UPDATE SET owner=max(owner,excluded.owner);
END;
INSERT INTO history_feed SELECT seq,event_agent,type,event_ref FROM events
 WHERE event_agent IS NOT NULL AND type GLOB 'agent.*' ORDER BY seq;
CREATE TRIGGER history_append AFTER INSERT ON events
 WHEN NEW.event_agent IS NOT NULL AND NEW.type GLOB 'agent.*'
 BEGIN INSERT INTO history_feed VALUES(NEW.seq,NEW.event_agent,NEW.type,NEW.event_ref); END;
