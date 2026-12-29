-- Additive, constant-work migration. No history scan or model calls here.
CREATE TABLE IF NOT EXISTS continuity_schema(version INTEGER PRIMARY KEY, applied INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS continuity_epochs(chat_id TEXT PRIMARY KEY REFERENCES chats(id), epoch INTEGER NOT NULL DEFAULT 0);
CREATE TABLE IF NOT EXISTS continuity_note_meta(bot_id TEXT NOT NULL REFERENCES bots(id),chat_id TEXT NOT NULL REFERENCES chats(id),topic TEXT NOT NULL,revision INTEGER NOT NULL,epoch INTEGER NOT NULL,kind TEXT NOT NULL,statement_kind TEXT NOT NULL,sources TEXT NOT NULL,PRIMARY KEY(bot_id,chat_id,topic));
CREATE TABLE IF NOT EXISTS continuity_source_state(message_seq INTEGER PRIMARY KEY,chat_id TEXT NOT NULL REFERENCES chats(id),revision INTEGER NOT NULL,status TEXT NOT NULL,successor INTEGER,updated INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS continuity_memory_guard(bot_id TEXT PRIMARY KEY REFERENCES bots(id),invalidated INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS continuity_obligations(id TEXT PRIMARY KEY,bot_id TEXT NOT NULL REFERENCES bots(id),chat_id TEXT NOT NULL REFERENCES chats(id),request_key TEXT NOT NULL,revision INTEGER NOT NULL,description TEXT NOT NULL,status TEXT NOT NULL,source_run_id TEXT NOT NULL REFERENCES runs(id),sources TEXT NOT NULL,link_kind TEXT NOT NULL,link_id TEXT NOT NULL,updated INTEGER NOT NULL,UNIQUE(bot_id,chat_id,request_key));
CREATE INDEX IF NOT EXISTS continuity_obligations_open ON continuity_obligations(bot_id,chat_id,status,id);
CREATE TABLE IF NOT EXISTS continuity_sessions(run_id TEXT PRIMARY KEY REFERENCES runs(id),bot_id TEXT NOT NULL REFERENCES bots(id),chat_id TEXT NOT NULL REFERENCES chats(id),epoch INTEGER NOT NULL,source_highwater INTEGER NOT NULL,provider TEXT NOT NULL,model TEXT NOT NULL,created INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS continuity_dependencies(run_id TEXT NOT NULL REFERENCES runs(id),source_chat_id TEXT NOT NULL REFERENCES chats(id),epoch INTEGER NOT NULL,PRIMARY KEY(run_id,source_chat_id));
CREATE INDEX IF NOT EXISTS continuity_dependency_source ON continuity_dependencies(source_chat_id,epoch);
-- Search is disposable. Its progress is not part of workspace transfer.
CREATE VIRTUAL TABLE IF NOT EXISTS continuity_search USING fts5(body, tokenize='porter unicode61');
CREATE TABLE IF NOT EXISTS continuity_index_progress(id INTEGER PRIMARY KEY CHECK(id=1),cursor INTEGER NOT NULL,complete INTEGER NOT NULL);
INSERT OR IGNORE INTO continuity_index_progress VALUES(1,0,0);
CREATE TRIGGER IF NOT EXISTS continuity_search_insert AFTER INSERT ON chat_messages BEGIN
  INSERT INTO continuity_search(rowid,body) VALUES(new.seq,new.body);
END;
CREATE TRIGGER IF NOT EXISTS continuity_search_delete AFTER DELETE ON chat_messages BEGIN
  DELETE FROM continuity_search WHERE rowid=old.seq;
END;
CREATE TRIGGER IF NOT EXISTS continuity_search_update AFTER UPDATE OF body ON chat_messages WHEN old.body<>new.body BEGIN
  DELETE FROM continuity_search WHERE rowid=old.seq;
  INSERT INTO continuity_search(rowid,body) VALUES(new.seq,new.body);
END;
-- Coarse invalidation deliberately covers legacy notes without source edges too.
-- Raw source records remain available; stale derived prose is excluded on read.
-- Reinstall on upgrade: IF NOT EXISTS would retain the faulty older trigger.
-- Only words count as sources. Most rows are cards that point at a record
-- (checklists, artifacts, panels, questions, connection cards) and the app
-- reposts, hides or retargets them as routine bookkeeping. Locking every
-- member's memory for that hid good notes for weeks. Forgetting or superseding
-- a source invalidates explicitly in continuity_store, without this trigger.
-- Bots cannot hide messages and neither can the owner hide a bot's, so hiding
-- a bot row is display only. A queued send nobody has read is not a source yet.
DROP TRIGGER IF EXISTS continuity_source_changed;
CREATE TRIGGER continuity_source_changed AFTER UPDATE OF body,suppressed ON chat_messages
WHEN ((old.body<>new.body AND old.kind IN ('message','voice_call','voice_recap','assistant','result','task_progress','handoff','collaboration','notice')
AND NOT (
  -- Promoting a final reply to the result trims its outer whitespace.
  old.kind='assistant' AND new.kind='result' AND new.run_id=old.run_id AND new.chat_id=old.chat_id AND new.sender=old.sender
  AND trim(new.body,char(9)||char(10)||char(13)||' ')=trim(old.body,char(9)||char(10)||char(13)||' ')
) AND NOT (
  -- This is a presentation-only transition, backed by the same durable call.
  -- Ending a call must not quarantine every participant's private memory.
  old.kind='voice_call' AND new.kind=old.kind AND new.run_id=old.run_id
  AND new.chat_id=old.chat_id AND new.sender=old.sender AND old.sender='user'
  AND old.body='Call in progress'
  AND EXISTS(SELECT 1 FROM voice_calls v WHERE v.message_seq=old.seq
    AND v.chat_id=old.chat_id AND v.seconds>=0
    AND new.body=printf('Call ended · %d:%02d',v.seconds/60,v.seconds%60))
) AND NOT (
  old.kind='result' AND new.kind=old.kind AND new.run_id=old.run_id AND new.chat_id=old.chat_id AND new.sender=old.sender
  AND EXISTS(SELECT 1 FROM runs r JOIN events repair ON repair.run_id=r.id AND repair.kind='routine_terminal_report_repaired'
    JOIN events original ON original.run_id=r.id AND original.kind='routine_provider_final'
    WHERE r.id=old.run_id AND r.status='completed' AND r.error='' AND new.body=r.output
      AND old.body='failed: '||json_extract(repair.body,'$.previous_error')
      AND json_extract(repair.body,'$.previous_status')='failed'
      AND json_extract(original.body,'$.text')=new.body)
)) OR (old.suppressed<>new.suppressed AND old.kind IN ('message','voice_call') AND (old.sender='user' OR old.sender LIKE 'human:%')))
AND old.seq NOT IN (SELECT message_seq FROM pending_queued_messages) BEGIN
  INSERT INTO continuity_epochs VALUES(old.chat_id,1) ON CONFLICT(chat_id) DO UPDATE SET epoch=epoch+1;
  INSERT INTO continuity_memory_guard SELECT value,1 FROM json_each((SELECT members FROM chats WHERE id=old.chat_id)) WHERE value IN(SELECT id FROM bots) ON CONFLICT(bot_id) DO UPDATE SET invalidated=1;
END;
CREATE TRIGGER IF NOT EXISTS continuity_source_deleted AFTER DELETE ON chat_messages WHEN EXISTS(SELECT 1 FROM chats WHERE id=old.chat_id) BEGIN
  INSERT INTO continuity_epochs VALUES(old.chat_id,1) ON CONFLICT(chat_id) DO UPDATE SET epoch=epoch+1;
  INSERT INTO continuity_memory_guard SELECT value,1 FROM json_each((SELECT members FROM chats WHERE id=old.chat_id)) WHERE value IN(SELECT id FROM bots) ON CONFLICT(bot_id) DO UPDATE SET invalidated=1;
END;
CREATE TRIGGER IF NOT EXISTS continuity_memory_replaced AFTER UPDATE OF memory ON bots WHEN old.memory<>new.memory BEGIN
  DELETE FROM continuity_memory_guard WHERE bot_id=new.id;
END;
CREATE TRIGGER IF NOT EXISTS continuity_receipt_changed AFTER UPDATE OF body ON events
WHEN old.kind='tool_result' AND old.body<>new.body BEGIN
  INSERT INTO continuity_epochs SELECT chat_id,1 FROM runs WHERE id=old.run_id AND chat_id IN(SELECT id FROM chats) ON CONFLICT(chat_id) DO UPDATE SET epoch=epoch+1;
  INSERT INTO continuity_memory_guard SELECT bot_id,1 FROM runs WHERE id=old.run_id AND bot_id IN(SELECT id FROM bots) ON CONFLICT(bot_id) DO UPDATE SET invalidated=1;
END;
CREATE TRIGGER IF NOT EXISTS continuity_receipt_deleted AFTER DELETE ON events
WHEN old.kind='tool_result' BEGIN
  INSERT INTO continuity_epochs SELECT chat_id,1 FROM runs WHERE id=old.run_id AND chat_id IN(SELECT id FROM chats) ON CONFLICT(chat_id) DO UPDATE SET epoch=epoch+1;
  INSERT INTO continuity_memory_guard SELECT bot_id,1 FROM runs WHERE id=old.run_id AND bot_id IN(SELECT id FROM bots) ON CONFLICT(bot_id) DO UPDATE SET invalidated=1;
END;
INSERT OR IGNORE INTO continuity_schema VALUES(2,unixepoch());

DROP VIEW IF EXISTS continuity_current_messages;
DROP VIEW IF EXISTS pending_queued_messages;
-- Start with the bounded queue (runs_status), not the entire chat history.
-- One send allocates all recipients in the same round. As soon as any recipient
-- starts or the owner explicitly steers it, the message becomes shared history.
CREATE VIEW pending_queued_messages AS
SELECT DISTINCT src.message_seq
FROM runs q
JOIN run_message_sources src ON src.run_id=q.id
JOIN message_send_modes mode ON mode.message_seq=src.message_seq
WHERE q.status='queued' AND mode.mode='queue'
AND NOT EXISTS (
  SELECT 1 FROM runs recipient
  JOIN run_message_sources other ON other.run_id=recipient.id
  WHERE recipient.round_id=q.round_id AND other.message_seq=src.message_seq
  AND (recipient.status<>'queued'
    OR EXISTS(SELECT 1 FROM steering_requests s JOIN runs active ON active.id=s.run_id
      WHERE s.source_run_id=recipient.id AND active.status IN ('running','awaiting_approval','awaiting_user'))
    OR EXISTS(SELECT 1 FROM followup_offer_sources f WHERE f.source_run_id=recipient.id))
);

-- Model-derived chat prose inherits the source epochs of its authoring run.
-- Pending sends stay in the owner's transcript, outside model reads and recall.
CREATE VIEW continuity_current_messages AS
SELECT m.* FROM chat_messages m WHERE m.suppressed=0
AND m.seq NOT IN (SELECT message_seq FROM pending_queued_messages)
AND NOT EXISTS(SELECT 1 FROM continuity_source_state s WHERE s.message_seq=m.seq AND s.status<>'active')
AND (m.sender='user' OR m.sender LIKE 'human:%' OR (
  COALESCE((SELECT epoch FROM continuity_sessions WHERE run_id=m.run_id),0)=COALESCE((SELECT epoch FROM continuity_epochs WHERE chat_id=m.chat_id),0)
  AND NOT EXISTS(SELECT 1 FROM continuity_dependencies d LEFT JOIN continuity_epochs e ON e.chat_id=d.source_chat_id WHERE d.run_id=m.run_id AND d.epoch<>COALESCE(e.epoch,0))));
