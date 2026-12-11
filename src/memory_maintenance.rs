//! Durable memory in two tiers. Core memory (`bots.memory`) is small and goes
//! into every owner-DM turn. The archive is unbounded, searchable and recalled
//! by relevance. Curation moves whatever leaves core into the archive verbatim,
//! so tightening core never discards a fact. No background inference or chat.
use crate::db::{self, Db, Run};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

/// Core size at which an owner-DM turn is asked to curate.
pub const PRESSURE_BYTES: usize = 28_000;
/// Largest core a curation may commit.
pub const COMPACT_BYTES: usize = 20_000;
/// Size a curation should aim for, leaving room for new core rules.
pub const TARGET_BYTES: usize = 16_000;
const PAGE_BYTES: usize = 8_000;
/// Adjacent blocks leaving core are grouped into archive entries up to this size.
const ARCHIVE_GROUP_BYTES: usize = 2_000;
const EXCERPT_BYTES: usize = 1_500;
const RECALL_BYTES: usize = 5_000;
const RECENT_BYTES: usize = 2_500;
const RECENT_SECONDS: i64 = 3 * 24 * 3600;

pub fn migrate(c: &Connection) -> Result<()> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS memory_versions(bot_id TEXT PRIMARY KEY REFERENCES bots(id) ON DELETE CASCADE,revision INTEGER NOT NULL);
      CREATE TABLE IF NOT EXISTS memory_overflow(id INTEGER PRIMARY KEY AUTOINCREMENT,bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,source_run TEXT NOT NULL,body TEXT NOT NULL,status TEXT NOT NULL,created INTEGER NOT NULL);
      CREATE INDEX IF NOT EXISTS memory_overflow_bot ON memory_overflow(bot_id,status,id);
      CREATE TABLE IF NOT EXISTS memory_snapshots(id TEXT PRIMARY KEY,bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,revision INTEGER NOT NULL,body TEXT NOT NULL,overflow_through INTEGER NOT NULL,created INTEGER NOT NULL,committed INTEGER NOT NULL DEFAULT 0,invalidated INTEGER NOT NULL DEFAULT 0,UNIQUE(bot_id,revision));
      CREATE TABLE IF NOT EXISTS memory_snapshot_reads(snapshot_id TEXT NOT NULL REFERENCES memory_snapshots(id) ON DELETE CASCADE,run_id TEXT NOT NULL,through_bytes INTEGER NOT NULL,PRIMARY KEY(snapshot_id,run_id));
      CREATE TRIGGER IF NOT EXISTS memory_version_changed AFTER UPDATE OF memory ON bots WHEN old.memory<>new.memory BEGIN
        INSERT INTO memory_versions VALUES(new.id,1) ON CONFLICT(bot_id) DO UPDATE SET revision=revision+1;
      END;
      CREATE TRIGGER IF NOT EXISTS memory_cleared AFTER UPDATE OF memory ON bots WHEN old.memory<>new.memory AND trim(new.memory)='' BEGIN
        UPDATE memory_overflow SET status='superseded' WHERE bot_id=new.id AND status='pending';
        UPDATE memory_snapshots SET invalidated=1 WHERE bot_id=new.id;
      END;
      CREATE TRIGGER IF NOT EXISTS memory_overflow_added AFTER INSERT ON memory_overflow BEGIN
        INSERT INTO memory_versions VALUES(new.bot_id,1) ON CONFLICT(bot_id) DO UPDATE SET revision=revision+1;
      END;
      CREATE TRIGGER IF NOT EXISTS memory_overflow_changed AFTER UPDATE OF status ON memory_overflow WHEN old.status<>new.status BEGIN
        INSERT INTO memory_versions VALUES(new.bot_id,1) ON CONFLICT(bot_id) DO UPDATE SET revision=revision+1;
      END;
      CREATE TRIGGER IF NOT EXISTS memory_archive_invalidated_insert AFTER INSERT ON continuity_memory_guard WHEN new.invalidated=1 BEGIN
        UPDATE memory_snapshots SET invalidated=1 WHERE bot_id=new.bot_id;
        UPDATE memory_overflow SET status='invalidated' WHERE bot_id=new.bot_id AND status<>'invalidated';
        INSERT INTO memory_versions VALUES(new.bot_id,1) ON CONFLICT(bot_id) DO UPDATE SET revision=revision+1;
      END;
      CREATE TRIGGER IF NOT EXISTS memory_archive_invalidated_update AFTER UPDATE OF invalidated ON continuity_memory_guard WHEN new.invalidated=1 BEGIN
        UPDATE memory_snapshots SET invalidated=1 WHERE bot_id=new.bot_id;
        UPDATE memory_overflow SET status='invalidated' WHERE bot_id=new.bot_id AND status<>'invalidated';
        INSERT INTO memory_versions VALUES(new.bot_id,1) ON CONFLICT(bot_id) DO UPDATE SET revision=revision+1;
      END;")?;
    c.execute_batch("CREATE TABLE IF NOT EXISTS memory_compaction_drafts(
      snapshot_id TEXT NOT NULL REFERENCES memory_snapshots(id) ON DELETE CASCADE,
      run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
      revision TEXT NOT NULL,body TEXT NOT NULL,PRIMARY KEY(snapshot_id,run_id));
      CREATE TRIGGER IF NOT EXISTS memory_draft_run_finished AFTER UPDATE OF status ON runs
      WHEN new.status IN ('completed','failed','cancelled','interrupted','withdrawn','steered')
      BEGIN DELETE FROM memory_compaction_drafts WHERE run_id=new.id; END;
      CREATE TRIGGER IF NOT EXISTS memory_draft_snapshot_closed AFTER UPDATE OF committed,invalidated ON memory_snapshots
      WHEN new.committed=1 OR new.invalidated=1
      BEGIN DELETE FROM memory_compaction_drafts WHERE snapshot_id=new.id; END;")?;
    // The archive follows the same privacy lifecycle as the base it came from:
    // an explicit clear or a source invalidation withdraws it, never resurrects.
    c.execute_batch("CREATE TABLE IF NOT EXISTS memory_archive(id INTEGER PRIMARY KEY AUTOINCREMENT,
        bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,body TEXT NOT NULL,origin TEXT NOT NULL,
        source_run TEXT NOT NULL DEFAULT '',status TEXT NOT NULL DEFAULT 'active',replaced_by INTEGER,created INTEGER NOT NULL);
      CREATE INDEX IF NOT EXISTS memory_archive_bot ON memory_archive(bot_id,status,id);
      CREATE VIRTUAL TABLE IF NOT EXISTS memory_archive_fts USING fts5(body,content='memory_archive',content_rowid='id',tokenize='unicode61 remove_diacritics 2');
      CREATE TRIGGER IF NOT EXISTS memory_archive_fts_insert AFTER INSERT ON memory_archive BEGIN
        INSERT INTO memory_archive_fts(rowid,body) VALUES(new.id,new.body);
      END;
      CREATE TRIGGER IF NOT EXISTS memory_archive_fts_delete AFTER DELETE ON memory_archive BEGIN
        INSERT INTO memory_archive_fts(memory_archive_fts,rowid,body) VALUES('delete',old.id,old.body);
      END;
      CREATE TRIGGER IF NOT EXISTS memory_archive_fts_update AFTER UPDATE OF body ON memory_archive BEGIN
        INSERT INTO memory_archive_fts(memory_archive_fts,rowid,body) VALUES('delete',old.id,old.body);
        INSERT INTO memory_archive_fts(rowid,body) VALUES(new.id,new.body);
      END;
      CREATE TRIGGER IF NOT EXISTS memory_archive_cleared AFTER UPDATE OF memory ON bots WHEN old.memory<>new.memory AND trim(new.memory)='' BEGIN
        UPDATE memory_archive SET status='cleared' WHERE bot_id=new.id AND status='active';
      END;
      CREATE TRIGGER IF NOT EXISTS memory_archive_guard_insert AFTER INSERT ON continuity_memory_guard WHEN new.invalidated=1 BEGIN
        UPDATE memory_archive SET status='invalidated' WHERE bot_id=new.bot_id AND status='active';
      END;
      CREATE TRIGGER IF NOT EXISTS memory_archive_guard_update AFTER UPDATE OF invalidated ON continuity_memory_guard WHEN new.invalidated=1 BEGIN
        UPDATE memory_archive SET status='invalidated' WHERE bot_id=new.bot_id AND status='active';
      END;")?;
    // One-time: additions that piled up while core was full were never shown to
    // their bot. Move them into the searchable archive instead of a huge curation.
    // Quarantined bots keep theirs pending for reconstruction.
    let done:bool=c.query_row("SELECT EXISTS(SELECT 1 FROM settings WHERE key='_memory_archive_v1')",[],|r|r.get(0))?;
    if !done {
        let tx=c.unchecked_transaction()?;
        tx.execute_batch("CREATE TEMP TABLE memory_archive_move AS SELECT o.id,o.bot_id,o.body,o.source_run,o.created FROM memory_overflow o
            WHERE o.status='pending' AND NOT EXISTS(SELECT 1 FROM continuity_memory_guard g WHERE g.bot_id=o.bot_id AND g.invalidated=1);
          INSERT INTO memory_archive(bot_id,body,origin,source_run,status,created)
            SELECT bot_id,body,'overflow',source_run,'active',created FROM memory_archive_move m
            WHERE m.id=(SELECT min(id) FROM memory_archive_move d WHERE d.bot_id=m.bot_id AND d.body=m.body) ORDER BY id;
          UPDATE memory_overflow SET status='archived' WHERE id IN(SELECT id FROM memory_archive_move);
          DROP TABLE temp.memory_archive_move;
          INSERT INTO settings(key,value) VALUES('_memory_archive_v1','1');")?;
        tx.commit()?;
    }
    Ok(())
}

fn invalid(c: &Connection, bot: &str) -> Result<bool> {
    Ok(c.query_row("SELECT EXISTS(SELECT 1 FROM continuity_memory_guard WHERE bot_id=? AND invalidated=1)", [bot], |r| r.get(0))?)
}
fn revision(c: &Connection, bot: &str) -> Result<i64> {
    Ok(c.query_row("SELECT revision FROM memory_versions WHERE bot_id=?", [bot], |r| r.get(0)).optional()?.unwrap_or(0))
}
fn current(c: &Connection, bot: &str) -> Result<String> {
    Ok(c.query_row("SELECT memory FROM bots WHERE id=?", [bot], |r| r.get(0))?)
}
fn private(run: &Run) -> bool { run.chat_id == format!("dm-{}", run.bot_id) }
fn valid_session(c: &Connection, run: &Run) -> Result<()> {
    ensure!(!crate::workspace_transfer::frozen(c)?, "Workspace is paused");
    ensure!(crate::continuity::store::session_valid(c, &run.id)?, "Sources changed during this session; rebuild context before saving memory");
    ensure!(c.query_row("SELECT EXISTS(SELECT 1 FROM runs WHERE id=? AND bot_id=? AND chat_id=?)", params![run.id,run.bot_id,run.chat_id], |r| r.get::<_,bool>(0))?, "Memory belongs to this bot and conversation only");
    Ok(())
}
pub(crate) fn private_valid(c: &Connection, run: &Run) -> Result<()> {
    ensure!(private(run), "Private memory is available only in your owner DM");
    valid_session(c, run)?;
    ensure!(!invalid(c, &run.bot_id)?, "Private memory is invalidated; reconstruct from allowed sources before compacting or reading archives");
    Ok(())
}
fn pending(c: &Connection, bot: &str) -> Result<Vec<(i64,String)>> {
    Ok(c.prepare("SELECT id,body FROM memory_overflow WHERE bot_id=? AND status='pending' ORDER BY id")?
        .query_map([bot], |r| Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<_>>()?)
}
fn append(base: &str, addition: &str) -> String {
    if base.is_empty() { addition.into() } else { format!("{base}\n\n{addition}") }
}
fn has_block(base: &str, addition: &str) -> bool {
    format!("\n\n{base}\n\n").contains(&format!("\n\n{addition}\n\n"))
}
fn stats(c: &Connection, bot: &str) -> Result<(usize,usize)> {
    let (count,bytes):(i64,i64)=c.query_row("SELECT count(*),COALESCE(sum(length(CAST(body AS BLOB))),0) FROM memory_overflow WHERE bot_id=? AND status='pending'", [bot], |r| Ok((r.get(0)?,r.get(1)?)))?;
    Ok((count as usize,bytes as usize))
}

/// Editors display the base, not overflow. Ordinary edits must preserve those
/// unseen accepted additions. An explicit clear must never resurrect old facts.
pub fn editor_replaced(c: &Connection, bot: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() {
        c.execute("UPDATE memory_overflow SET status='superseded' WHERE bot_id=? AND status='pending'", [bot])?;
        c.execute("UPDATE memory_snapshots SET invalidated=1 WHERE bot_id=?", [bot])?;
    }
    // Even an explicit same-text save is a new intent, invalidating old snapshots.
    c.execute("INSERT INTO memory_versions VALUES(?,1) ON CONFLICT(bot_id) DO UPDATE SET revision=revision+1", [bot])?;
    Ok(())
}

fn remember_archive(db: &Db, run: &Run, args: &Value, text: &str, mode: &str) -> Result<Value> {
    ensure!(mode!="replace","Replace applies to core memory; use replaces=archive_id to correct an archived entry");
    let text=text.trim();
    ensure!(!text.is_empty(),"Memory addition must not be empty");
    let mut c=db.0.lock().unwrap();
    let tx=c.transaction()?;
    valid_session(&tx,run)?;
    let replaces=args.get("replaces").filter(|v|!v.is_null());
    if let Some(old)=replaces {
        // Archive ids are only visible in the owner DM, so only it can correct them.
        ensure!(private(run),"Correcting archived memory requires your owner DM");
        ensure!(!invalid(&tx,&run.bot_id)?,"Private memory is invalidated; save the new fact without replaces");
        let old=old.as_i64().ok_or_else(||anyhow::anyhow!("replaces must be an archive_id"))?;
        ensure!(tx.query_row("SELECT EXISTS(SELECT 1 FROM memory_archive WHERE id=? AND bot_id=? AND status='active')",params![old,run.bot_id],|r|r.get::<_,bool>(0))?,"Archived memory {old} is unavailable");
    }
    // New details go to the note log (OptMem); a correction retires the old entry.
    if let Some(old)=replaces.and_then(Value::as_i64) {
        tx.execute("UPDATE memory_archive SET status='superseded' WHERE id=? AND bot_id=?",params![old,run.bot_id])?;
    }
    let ids=crate::memory_notes::save(&tx,&run.bot_id,&run.id,text)?;
    let compress=crate::memory_notes::next(&tx,run)?;
    tx.commit()?;
    Ok(json!({"saved":true,"scope":"archive","note_ids":ids,"compress":compress,"text":"Saved as memory notes. They appear in bot.memory_notes in your owner DM and memory_search finds them word for word."}))
}

pub fn remember(db: &Db, run: &Run, args: &Value) -> Result<Value> {
    let proposed=args["text"].as_str().ok_or_else(||anyhow::anyhow!("Missing memory text"))?;
    ensure!(proposed.len()<=db::BOT_MEMORY_MAX_BYTES,"Each memory save is limited to 64,000 UTF-8 bytes; split larger additions into meaningful facts");
    let mode=args.get("mode").map(|v|v.as_str().unwrap_or("")).unwrap_or("legacy");
    ensure!(matches!(mode,"legacy"|"append"|"replace"),"Memory mode must be append or replace");
    ensure!(mode!="replace" || private(run),"Memory replacement requires your owner DM. Use mode=append here");
    // Calls without a scope keep the original core behaviour.
    let scope=args.get("scope").and_then(Value::as_str).unwrap_or("core");
    ensure!(matches!(scope,"core"|"archive"),"Memory scope must be core or archive");
    if scope=="archive" { return remember_archive(db,run,args,proposed,mode); }
    let mut c=db.0.lock().unwrap();
    let tx=c.transaction()?;
    valid_session(&tx,run)?;
    let old=current(&tx,&run.bot_id)?;
    let replacement=mode!="append" && private(run);
    let quarantined=invalid(&tx,&run.bot_id)?;
    // New observations must not be lost merely because an older base is
    // quarantined. Keep them separate; never append to or validate that base.
    if quarantined && !replacement {
        ensure!(mode=="append", "Use mode=append to save new facts separately while private memory needs reconstruction");
        ensure!(!proposed.trim().is_empty(), "Memory addition must not be empty");
        tx.execute("INSERT INTO memory_overflow(bot_id,source_run,body,status,created) SELECT ?,?,?,'pending',? WHERE NOT EXISTS(SELECT 1 FROM memory_overflow WHERE bot_id=? AND status='pending' AND body=?)",params![run.bot_id,run.id,proposed,db::now(),run.bot_id,proposed])?;
        let (count,bytes)=stats(&tx,&run.bot_id)?;
        tx.commit()?;
        return Ok(json!({"saved":true,"base_invalidated":true,"pending_count":count,"pending_bytes":bytes,"text":"New facts saved separately and retained verbatim. The old private memory is still quarantined. In your owner DM, read the pending additions with memory_read(pending_only=true) and reconstruct the base from current permitted sources with remember(mode=replace). Do not ask the owner to repeat saved facts."}));
    }
    if replacement {
        editor_replaced(&tx,&run.bot_id,proposed)?;
        tx.execute("UPDATE bots SET memory=? WHERE id=?",params![proposed,run.bot_id])?;
        // Explicit reconstruction is valid even when its text matches the old
        // base. Accepted new additions stay pending until compaction folds them.
        tx.execute("DELETE FROM continuity_memory_guard WHERE bot_id=?",[&run.bot_id])?;
    } else {
        let addition=proposed;
        ensure!(!addition.trim().is_empty(),"Memory addition must not be empty");
        // Legacy shared callers sometimes supplied the old text followed by a
        // new fact. Retain the old merge behavior without losing pending facts.
        let merged=if mode=="legacy" && (old.is_empty() || proposed.contains(&old)) { proposed.to_owned() }
            else { append(&old,addition) };
        let duplicate=has_block(&old,addition) || tx.query_row("SELECT EXISTS(SELECT 1 FROM memory_overflow WHERE bot_id=? AND status='pending' AND body=?)",params![run.bot_id,addition],|r|r.get::<_,bool>(0))?;
        if !duplicate {
            if merged.len()<=db::BOT_MEMORY_MAX_BYTES && stats(&tx,&run.bot_id)?.0==0 {
                tx.execute("UPDATE bots SET memory=? WHERE id=?",params![merged,run.bot_id])?;
            } else {
                tx.execute("INSERT INTO memory_overflow(bot_id,source_run,body,status,created) VALUES(?,?,?,'pending',?)",params![run.bot_id,run.id,addition,db::now()])?;
            }
        }
    }
    let bytes=current(&tx,&run.bot_id)?.len();
    let (count,pending_bytes)=stats(&tx,&run.bot_id)?;
    tx.commit()?;
    Ok(json!({"text":if count>0 {"Memory saved locally. The new facts are retained verbatim in durable pending memory. Compact the existing base in your owner DM before folding them in; do not ask the owner to repeat them."} else if bytes>=PRESSURE_BYTES {"Memory saved locally. Memory is nearing capacity; compact the existing base in your owner DM now."} else {"Memory saved locally."},"saved":true,"memory_bytes":bytes,"pending_count":count,"pending_bytes":pending_bytes,"compaction_needed":bytes>=PRESSURE_BYTES || count>0}))
}

pub fn context(db: &Db, run: &Run) -> Result<Value> {
    if !private(run) { return Ok(Value::Null); }
    let c=db.0.lock().unwrap();
    if !crate::continuity::store::session_valid(&c,&run.id)? { return Ok(json!({"invalidated":true,"instructions":"Source history changed during this turn. Rebuild context before saving memory."})); }
    if invalid(&c,&run.bot_id)? {
        let (count,bytes)=stats(&c,&run.bot_id)?;
        let text=pending(&c,&run.bot_id)?.into_iter().map(|(_,body)|body).collect::<Vec<_>>().join("\n\n");
        return Ok(json!({"invalidated":true,"reconstruction_needed":true,"pending_count":count,"pending_bytes":bytes,"pending_additions":crate::runtime::bounded(&text,PAGE_BYTES),"pending_shortened":text.len()>PAGE_BYTES,"instructions":"The old private memory is quarantined, not erased. Continue saving new facts with remember(mode=append); they are retained separately. Read all new additions with memory_read(pending_only=true,offset). Reconstruct the old base from current permitted source messages, notes and receipts, then save it with remember(mode=replace); pending additions remain saved separately. Do not read invalid archives, infer missing work never happened, or ask the owner to repeat retained facts. Before claiming what was or was not completed, search and read the relevant conversation and recorded results, including newer corrections."}));
    }
    let memory=current(&c,&run.bot_id)?;
    let (count,bytes)=stats(&c,&run.bot_id)?;
    let archived=archive_count(&c,&run.bot_id)?;
    if memory.len()<PRESSURE_BYTES && count==0 {
        return Ok(json!({"due":false,"memory_bytes":memory.len(),"pending_count":0,"archive_entries":archived}));
    }
    let mut remaining=PAGE_BYTES;
    let mut additions=Vec::new();
    for (id,body) in pending(&c,&run.bot_id)? {
        if remaining==0 { break; }
        let excerpt=crate::runtime::bounded(&body,remaining);
        remaining-=excerpt.len();
        additions.push(json!({"id":id,"text":excerpt,"shortened":excerpt.len()<body.len()}));
    }
    Ok(json!({"due":true,"memory_bytes":memory.len(),"pending_count":count,"pending_bytes":bytes,"pending_additions":additions,"pending_shortened":bytes>PAGE_BYTES,"read_pending_offset":memory.len(),"compaction_needed":true,"archive_entries":archived,"target_bytes":TARGET_BYTES,"max_bytes":COMPACT_BYTES,"instructions":CURATE}))
}

const CURATE: &str = "Core memory is over its size. Curate it quietly during this private turn before proceeding. Call memory_compact with no arguments, read every snapshot page with memory_read(snapshot_id,offset); the snapshot includes pending additions and lists numbered blocks. Keep in core only what must shape every turn: standing rules, preferences, prohibitions, responsibilities, active commitments and key people. Remove everything else with memory_compact(snapshot_id,drop_blocks:[indices]) — engagement details, receipts, IDs, completed work and history. Removed blocks move verbatim to the searchable archive and are recalled when relevant, so nothing is lost. Use edits for small condensing; avoid rewriting the whole text. Aim for 16,000 UTF-8 bytes; maximum 20,000. Never alter work rules or role instructions as curation. Do not ask the owner to repeat facts.";

fn blocks(text: &str) -> Vec<&str> {
    text.split("\n\n").map(str::trim).filter(|b| !b.is_empty()).collect()
}
/// Numbered block index so curation can drop whole sections by number instead
/// of reproducing their text. Largest first; previews are for orientation only.
fn block_index(text: &str) -> Value {
    let parts=blocks(text);
    let mut rows:Vec<(usize,&str)>=parts.iter().copied().enumerate().collect();
    rows.sort_by(|a,b| b.1.len().cmp(&a.1.len()).then(a.0.cmp(&b.0)));
    let listed:Vec<Value>=rows.iter().take(120).map(|(i,b)| json!({"index":i,"bytes":b.len(),"preview":crate::runtime::bounded(b.lines().next().unwrap_or(""),90)})).collect();
    json!({"count":parts.len(),"largest_first":listed,"omitted":parts.len().saturating_sub(listed.len())})
}
fn composed(c: &Connection, bot: &str, through: i64) -> Result<String> {
    let mut text=current(c,bot)?;
    for (id,body) in pending(c,bot)? { if id<=through { text=append(&text,&body); } }
    Ok(text)
}
fn archive_count(c: &Connection, bot: &str) -> Result<i64> {
    Ok(c.query_row("SELECT count(*) FROM memory_archive WHERE bot_id=? AND status='active'",[bot],|r|r.get(0))?)
}
fn archive_insert(c: &Connection, bot: &str, body: &str, origin: &str, run: &str) -> Result<i64> {
    if let Some(id)=c.query_row("SELECT id FROM memory_archive WHERE bot_id=? AND status='active' AND body=?",params![bot,body],|r|r.get(0)).optional()? { return Ok(id); }
    c.execute("INSERT INTO memory_archive(bot_id,body,origin,source_run,status,created) VALUES(?,?,?,?,'active',?)",params![bot,body,origin,run,db::now()])?;
    Ok(c.last_insert_rowid())
}
const STOP: &[&str] = &["the","and","for","are","but","not","you","your","yours","with","this","that","these","those","have","has","had","was","were","will","would","can","could","should","from","they","them","their","there","then","than","what","when","where","which","who","whom","why","how","all","any","about","into","onto","just","also","been","being","does","did","done","its","our","ours","out","off","over","please","thanks","thank","okay","yes","now","one","get","got","let","lets","make","made","see","sure","want","need","new","use","via","per"];
/// Plain words become an OR query; FTS operators in user text never reach MATCH.
fn fts_query(text: &str) -> Option<String> {
    let mut words:Vec<String>=Vec::new();
    for word in text.split(|ch:char| !ch.is_alphanumeric()) {
        let word=word.to_lowercase();
        // Numbers are often the distinguishing part of a reference ("scan 7").
        let short=word.chars().count()<3 && !word.chars().any(|ch| ch.is_numeric());
        if word.is_empty() || short || STOP.contains(&word.as_str()) || words.contains(&word) { continue; }
        words.push(word);
        if words.len()>=24 { break; }
    }
    (!words.is_empty()).then(|| words.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(" OR "))
}
fn archive_matches(c: &Connection, bot: &str, query: &str, limit: i64, offset: i64) -> Result<Vec<(i64,i64,String,String)>> {
    Ok(c.prepare("SELECT a.id,a.created,a.origin,a.body FROM memory_archive_fts JOIN memory_archive a ON a.id=memory_archive_fts.rowid WHERE memory_archive_fts MATCH ? AND a.bot_id=? AND a.status='active' ORDER BY bm25(memory_archive_fts),a.id DESC LIMIT ? OFFSET ?")?
        .query_map(params![query,bot,limit,offset],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?.collect::<rusqlite::Result<_>>()?)
}
fn excerpt(id: i64, created: i64, body: &str, budget: usize) -> Value {
    let text=crate::runtime::bounded(body,budget.min(EXCERPT_BYTES));
    json!({"archive_id":id,"created":created,"text":text,"shortened":text.len()<body.len()})
}

/// Archive entries relevant to the current request, plus recent saves, for an
/// owner-DM turn. Shared rooms and quarantined memory receive nothing.
pub fn recall(db: &Db, run: &Run) -> Result<Value> {
    if !private(run) { return Ok(Value::Null); }
    let c=db.0.lock().unwrap();
    if !crate::continuity::store::session_valid(&c,&run.id)? || invalid(&c,&run.bot_id)? { return Ok(Value::Null); }
    let total=archive_count(&c,&run.bot_id)?;
    if total==0 { return Ok(Value::Null); }
    let mut seen=Vec::new();
    let mut relevant=Vec::new();
    let mut used=0;
    if let Some(query)=fts_query(crate::runtime::bounded(&run.prompt,4000)) {
        for (id,created,_,body) in archive_matches(&c,&run.bot_id,&query,8,0)? {
            if used>=RECALL_BYTES { break; }
            let item=excerpt(id,created,&body,RECALL_BYTES-used);
            used+=item["text"].as_str().unwrap_or("").len();
            seen.push(id);relevant.push(item);
        }
    }
    let mut recent=Vec::new();
    let mut used=0;
    let rows:Vec<(i64,i64,String)>=c.prepare("SELECT id,created,body FROM memory_archive WHERE bot_id=? AND status='active' AND created>=? ORDER BY id DESC LIMIT 6")?
        .query_map(params![run.bot_id,db::now()-RECENT_SECONDS],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?.collect::<rusqlite::Result<_>>()?;
    for (id,created,body) in rows {
        if used>=RECENT_BYTES { break; }
        if seen.contains(&id) { continue; }
        let item=excerpt(id,created,&body,RECENT_BYTES-used);
        used+=item["text"].as_str().unwrap_or("").len();
        recent.push(item);
    }
    Ok(json!({"archive_entries":total,"relevant":relevant,"recent":recent,"instructions":"Archived memory matched to this request and recent saves. Search more with memory_search; read a full entry with memory_read(archive_id). Archived facts are historical context: newer corrections, core memory and live state win."}))
}

/// Owner-DM search across the archive. An empty query lists the newest entries.
pub fn search(db: &Db, run: &Run, args: &Value) -> Result<Value> {
    // A note range ("#16-31") opens that summary into its halves.
    if let Some(node)=args["query"].as_str().map(str::trim).filter(|q|q.starts_with('#') && q[1..].contains('-') && !q.contains(' ')) {
        return crate::memory_notes::zoom(db,run,&json!({"node":node}));
    }
    let c=db.0.lock().unwrap();
    private_valid(&c,run)?;
    let limit=args["limit"].as_i64().unwrap_or(8).clamp(1,20);
    let offset=args["offset"].as_i64().unwrap_or(0).max(0);
    let query=args["query"].as_str().unwrap_or("");
    let rows=if query.trim().is_empty() {
        c.prepare("SELECT id,created,origin,body FROM memory_archive WHERE bot_id=? AND status='active' ORDER BY id DESC LIMIT ? OFFSET ?")?
            .query_map(params![run.bot_id,limit,offset],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?.collect::<rusqlite::Result<Vec<(i64,i64,String,String)>>>()?
    } else {
        let Some(fts)=fts_query(query) else { return Ok(json!({"notes":crate::memory_notes::search(&c,run,query,offset)?,"items":[],"archive_entries":archive_count(&c,&run.bot_id)?})); };
        archive_matches(&c,&run.bot_id,&fts,limit,offset)?
    };
    let more=rows.len() as i64==limit;
    let items:Vec<Value>=rows.iter().map(|(id,created,origin,body)| { let mut v=excerpt(*id,*created,body,EXCERPT_BYTES); v["origin"]=json!(origin); v }).collect();
    let notes=crate::memory_notes::search(&c,run,query,args["notes_offset"].as_i64().unwrap_or(offset).max(0))?;
    Ok(json!({"notes":notes,"items":items,"next_offset":if more {Some(offset+limit)} else {None},"archive_entries":archive_count(&c,&run.bot_id)?,"instructions":"Read a shortened entry with memory_read(archive_id). Correct an entry with remember(scope=archive,replaces=archive_id). Historical context, not current authority."}))
}

/// Owner-facing archive listing for the memory editor.
pub fn owner_archive(db: &Db, bot: &str, query: &str, offset: i64) -> Result<Value> {
    let c=db.0.lock().unwrap();
    let limit=50;
    // Memory notes come first (newest first), then the older archive entries.
    let note_count=crate::memory_notes::owner_count(&c,bot,query)?;
    let mut items=crate::memory_notes::owner_list(&c,bot,query,limit,offset)?;
    let archive_offset=(offset-note_count).max(0);
    let archive_limit=limit-items.len() as i64;
    let rows=if archive_limit==0 { vec![] } else { match fts_query(query) {
        Some(fts) if !query.trim().is_empty() => archive_matches(&c,bot,&fts,archive_limit,archive_offset)?,
        _ => c.prepare("SELECT id,created,origin,body FROM memory_archive WHERE bot_id=? AND status='active' ORDER BY id DESC LIMIT ? OFFSET ?")?
            .query_map(params![bot,archive_limit,archive_offset],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))?.collect::<rusqlite::Result<_>>()?,
    }};
    items.extend(rows.into_iter().map(|(id,created,origin,body):(i64,i64,String,String)| json!({"id":id,"created":created,"origin":origin,"text":body})));
    let more=items.len() as i64==limit;
    Ok(json!({"items":items,"total":archive_count(&c,bot)?+crate::memory_notes::owner_count(&c,bot,"")?,"next_offset":if more {Some(offset+limit)} else {None}}))
}
/// The owner can delete an archive entry outright; it is never recalled again.
/// Memory notes are listed with negative ids (-(index+1)).
pub fn owner_archive_remove(db: &Db, bot: &str, id: i64) -> Result<()> {
    let c=db.0.lock().unwrap();
    if id<0 { return crate::memory_notes::owner_remove(&c,bot,-id-1); }
    ensure!(c.execute("DELETE FROM memory_archive WHERE id=? AND bot_id=? AND status='active'",params![id,bot])?==1,"Archived memory not found");
    Ok(())
}

fn page(text: &str, offset: usize) -> Result<Value> {
    ensure!(offset<=text.len() && text.is_char_boundary(offset),"Invalid memory offset");
    let part=crate::runtime::bounded(&text[offset..],PAGE_BYTES);
    Ok(json!({"memory":part,"offset":offset,"next_offset":if offset+part.len()<text.len(){Some(offset+part.len())}else{None},"total_bytes":text.len()}))
}
fn offset(args: &Value) -> Result<usize> {
    match args.get("offset") {
        None => Ok(0),
        Some(v) => usize::try_from(v.as_u64().ok_or_else(||anyhow::anyhow!("Invalid memory offset"))?).map_err(Into::into),
    }
}
pub fn read(db: &Db, run: &Run, args: &Value) -> Result<Value> {
    let c=db.0.lock().unwrap();
    if args["pending_only"].as_bool()==Some(true) {
        ensure!(private(run), "Private memory is available only in your owner DM");
        valid_session(&c,run)?;
        ensure!(args["snapshot_id"].is_null(), "Pending memory cannot be combined with an archive snapshot");
        let text=pending(&c,&run.bot_id)?.into_iter().map(|(_,body)|body).collect::<Vec<_>>().join("\n\n");
        let mut out=page(&text,offset(args)?)?;
        out["pending_only"]=json!(true);
        out["base_invalidated"]=json!(invalid(&c,&run.bot_id)?);
        return Ok(out);
    }
    private_valid(&c,run)?;
    if let Some(id)=args["archive_id"].as_i64() {
        ensure!(args["snapshot_id"].is_null(), "Read an archive entry or a snapshot, not both");
        let (body,status,created,replaced_by):(String,String,i64,Option<i64>)=c.query_row("SELECT body,status,created,replaced_by FROM memory_archive WHERE id=? AND bot_id=? AND status IN ('active','superseded')",params![id,run.bot_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?.ok_or_else(||anyhow::anyhow!("Archived memory is unavailable"))?;
        let mut out=page(&body,offset(args)?)?;
        out["archive_id"]=json!(id);out["status"]=json!(status);out["created"]=json!(created);out["replaced_by"]=json!(replaced_by);
        return Ok(out);
    }
    let snapshot_id=args["snapshot_id"].as_str();
    let mut text=if let Some(id)=snapshot_id {
        c.query_row("SELECT body FROM memory_snapshots WHERE id=? AND bot_id=? AND invalidated=0",params![id,run.bot_id],|r|r.get::<_,String>(0)).optional()?.ok_or_else(||anyhow::anyhow!("Memory snapshot is unavailable or invalidated"))?
    } else { current(&c,&run.bot_id)? };
    if snapshot_id.is_none() { for (_,body) in pending(&c,&run.bot_id)? {text=append(&text,&body);} }
    let mut out=page(&text,offset(args)?)?;
    if let Some(id)=snapshot_id {
        let start=offset(args)?;
        let end=start+out["memory"].as_str().unwrap().len();
        c.execute("INSERT INTO memory_snapshot_reads VALUES(?,?,?) ON CONFLICT(snapshot_id,run_id) DO UPDATE SET through_bytes=max(through_bytes,excluded.through_bytes) WHERE through_bytes>=?",params![id,run.id,if start==0{end}else{0},start])?;
        // Sequential or overlapping reads extend coverage; skipping a page does not.
        c.execute("UPDATE memory_snapshot_reads SET through_bytes=max(through_bytes,?) WHERE snapshot_id=? AND run_id=? AND through_bytes>=?",params![end,id,run.id,start])?;
    }
    out["snapshot_id"]=json!(snapshot_id);
    out["includes_pending"]=json!(snapshot_id.is_none());
    Ok(out)
}
pub fn snapshot(db: &Db, run: &Run) -> Result<Value> {
    let mut c=db.0.lock().unwrap();
    let tx=c.transaction()?;
    private_valid(&tx,run)?;
    let rev=revision(&tx,&run.bot_id)?;
    let through:i64=tx.query_row("SELECT COALESCE(max(id),0) FROM memory_overflow WHERE bot_id=? AND status='pending'",[&run.bot_id],|r|r.get(0))?;
    // Curation covers core plus every pending addition, so new facts can be
    // condensed or archived instead of refilling core verbatim.
    let memory=composed(&tx,&run.bot_id,through)?;
    let existing:Option<(String,String,i64,bool)>=tx.query_row("SELECT id,body,overflow_through,committed FROM memory_snapshots WHERE bot_id=? AND revision=? AND invalidated=0",params![run.bot_id,rev],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?;
    let id=if let Some((id,body,old_through,committed))=existing {
        // Snapshots prepared by older servers held only the base. Refresh an
        // uncommitted one to the full text; earlier page coverage no longer counts.
        if !committed && (body!=memory || old_through!=through) {
            tx.execute("UPDATE memory_snapshots SET body=?,overflow_through=? WHERE id=?",params![memory,through,id])?;
            tx.execute("DELETE FROM memory_snapshot_reads WHERE snapshot_id=?",[&id])?;
        }
        id
    } else {
        let id=db::id();
        tx.execute("INSERT INTO memory_snapshots(id,bot_id,revision,body,overflow_through,created) VALUES(?,?,?,?,?,?)",params![id,run.bot_id,rev,memory,through,db::now()])?;
        id
    };
    let (count,bytes)=stats(&tx,&run.bot_id)?;
    let mut out=page(&memory,0)?;
    tx.execute("INSERT INTO memory_snapshot_reads VALUES(?,?,?) ON CONFLICT(snapshot_id,run_id) DO UPDATE SET through_bytes=max(through_bytes,excluded.through_bytes)",params![id,run.id,out["memory"].as_str().unwrap().len()])?;
    out["snapshot_id"]=json!(id);
    out["pending_count"]=json!(count);
    out["pending_bytes"]=json!(bytes);
    out["includes_pending"]=json!(true);
    out["target_bytes"]=json!(TARGET_BYTES);
    out["max_bytes"]=json!(COMPACT_BYTES);
    out["blocks"]=block_index(&memory);
    out["instructions"]=json!("Read all remaining snapshot pages with memory_read using this snapshot_id. Blocks are separated by blank lines and numbered from 0. Then commit a smaller core: memory_compact(snapshot_id,drop_blocks:[indices]) removes whole blocks, optionally with edits:[{find,replace}] to condense what stays; or submit text. Removed or rewritten blocks move verbatim to the searchable archive. Keep standing rules, preferences, prohibitions, responsibilities, active commitments and key people in core.");
    tx.commit()?;
    Ok(out)
}
pub fn compact(db: &Db, run: &Run, args: &Value) -> Result<Value> {
    let id=args["snapshot_id"].as_str().ok_or_else(||anyhow::anyhow!("Prepare a memory snapshot first"))?;
    let mut c=db.0.lock().unwrap();
    let tx=c.transaction()?;
    private_valid(&tx,run)?;
    let (rev,old,through,committed):(i64,String,i64,bool)=tx.query_row("SELECT revision,body,overflow_through,committed FROM memory_snapshots WHERE id=? AND bot_id=? AND invalidated=0",params![id,run.bot_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?.ok_or_else(||anyhow::anyhow!("Memory snapshot is unavailable or invalidated"))?;
    ensure!(!committed,"This memory snapshot was already compacted; read the current memory before making another change");
    let read_through:i64=tx.query_row("SELECT through_bytes FROM memory_snapshot_reads WHERE snapshot_id=? AND run_id=?",params![id,run.id],|r|r.get(0)).optional()?.unwrap_or(0);
    ensure!(read_through as usize==old.len(),"Read every snapshot page before compacting; unread memory must not be discarded");
    let base=current(&tx,&run.bot_id)?;
    ensure!(revision(&tx,&run.bot_id)?==rev && composed(&tx,&run.bot_id,through)?==old,"Memory changed after the snapshot; prepare a new snapshot and preserve the latest facts");
    let text=args.get("text").filter(|v|!v.is_null());
    let draft=args.get("draft_id").filter(|v|!v.is_null());
    let drops=args.get("drop_blocks").filter(|v|!v.is_null());
    let edits=args.get("edits").filter(|v|!v.is_null());
    let mut proposed=if let Some(text)=text {
        ensure!(draft.is_none() && drops.is_none() && edits.is_none(),"Supply text alone, or drop_blocks/edits (optionally on a draft_id)");
        text.as_str().ok_or_else(||anyhow::anyhow!("Memory text must be a string"))?.to_owned()
    } else {
        ensure!(drops.is_some() || edits.is_some(),"Supply text, drop_blocks, or edits");
        if let Some(draft)=draft {
            let draft=draft.as_str().ok_or_else(||anyhow::anyhow!("Invalid draft_id"))?;
            let (revision,body):(String,String)=tx.query_row("SELECT revision,body FROM memory_compaction_drafts WHERE snapshot_id=? AND run_id=?",params![id,run.id],|r|Ok((r.get(0)?,r.get(1)?))).optional()?.ok_or_else(||anyhow::anyhow!("No draft in this run; submit compacted text first"))?;
            ensure!(revision==draft,"Draft changed; use the latest returned draft_id");
            body
        } else { old.clone() }
    };
    // Block numbers refer to the source being revised (the draft, else the snapshot).
    if let Some(drops)=drops {
        let drops=drops.as_array().ok_or_else(||anyhow::anyhow!("drop_blocks must be a list of block numbers"))?;
        let parts=blocks(&proposed);
        ensure!(!drops.is_empty() && drops.len()<=parts.len(),"List one or more block numbers to drop");
        let mut dropped=Vec::new();
        for value in drops {
            let index=value.as_u64().map(|v|v as usize).filter(|v|*v<parts.len()).ok_or_else(||anyhow::anyhow!("Block number {value} is not in this text; it has {} blocks numbered from 0",parts.len()))?;
            ensure!(!dropped.contains(&index),"Block {index} is listed twice");
            dropped.push(index);
        }
        proposed=parts.iter().enumerate().filter(|(i,_)|!dropped.contains(i)).map(|(_,b)|*b).collect::<Vec<_>>().join("\n\n");
    }
    if let Some(edits)=edits {
        let edits=edits.as_array().ok_or_else(||anyhow::anyhow!("Supply edits as [{{find,replace}}]"))?;
        ensure!(!edits.is_empty() && edits.len()<=20,"Use one to twenty exact edits");
        for edit in edits {
            let find=edit["find"].as_str().filter(|s|!s.is_empty()).ok_or_else(||anyhow::anyhow!("Each edit needs nonempty find text"))?;
            let replace=edit["replace"].as_str().ok_or_else(||anyhow::anyhow!("Each edit needs replacement text"))?;
            let count=proposed.match_indices(find).count();
            ensure!(count==1,"Edit must match exactly once (found {count}); include enough surrounding text, or drop the whole block with drop_blocks");
            proposed=proposed.replacen(find,replace,1);
            ensure!(proposed.len()<=128_000,"Draft exceeds 128,000 UTF-8 bytes");
        }
    }
    proposed=proposed.trim().to_owned();
    ensure!(!proposed.is_empty() && proposed.len()<=128_000,"Compaction draft must contain 1–128,000 UTF-8 bytes");
    if proposed.len()>COMPACT_BYTES {
        let draft_id=db::id();let bytes=proposed.len();
        tx.execute("INSERT INTO memory_compaction_drafts VALUES(?,?,?,?) ON CONFLICT(snapshot_id,run_id) DO UPDATE SET revision=excluded.revision,body=excluded.body",params![id,run.id,draft_id,proposed])?;
        let index=block_index(&proposed);
        tx.commit()?;
        return Ok(json!({"saved":false,"status":"needs_revision","snapshot_id":id,"draft_id":draft_id,"draft_bytes":bytes,"max_bytes":COMPACT_BYTES,"reduce_by_at_least":bytes-COMPACT_BYTES,"target_bytes":TARGET_BYTES,"draft_blocks":index,"text":"Saved memory is unchanged. Shrink this private draft with memory_compact(snapshot_id,draft_id,drop_blocks:[indices]) using the draft's block numbers above, optionally with edits. Dropped blocks move to the archive, so drop whole sections of detail rather than trimming sentences. Commit happens only after all validation passes."}));
    }
    ensure!(old.is_empty() || proposed.len()<old.len(),"Curation must reduce core memory");
    // Everything leaving core is archived verbatim, grouped with its neighbours.
    let mut groups:Vec<String>=Vec::new();
    let mut group=String::new();
    for block in blocks(&old) {
        if proposed.contains(block) {
            if !group.is_empty() { groups.push(std::mem::take(&mut group)); }
            continue;
        }
        if !group.is_empty() && group.len()+block.len()+2>ARCHIVE_GROUP_BYTES { groups.push(std::mem::take(&mut group)); }
        group=append(&group,block);
    }
    if !group.is_empty() { groups.push(group); }
    for body in &groups { archive_insert(&tx,&run.bot_id,body,"curation",&run.id)?; }
    // Check and replacement share this transaction. The ordinary memory trigger
    // clears invalidation, so never write before checking the guard above.
    ensure!(tx.execute("UPDATE bots SET memory=? WHERE id=? AND memory=?",params![proposed,run.bot_id,base])?==1,"Memory changed while compacting");
    let folded=tx.execute("UPDATE memory_overflow SET status='folded' WHERE bot_id=? AND status='pending' AND id<=?",params![run.bot_id,through])?;
    tx.execute("UPDATE memory_snapshots SET committed=1 WHERE id=?",[id])?;
    let (count,bytes)=stats(&tx,&run.bot_id)?;
    let archived=archive_count(&tx,&run.bot_id)?;
    tx.commit()?;
    Ok(json!({"saved":true,"snapshot_id":id,"memory_bytes":proposed.len(),"folded_count":folded,"archived_blocks":groups.len(),"archive_entries":archived,"pending_count":count,"pending_bytes":bytes,"compaction_needed":proposed.len()>=PRESSURE_BYTES || count>0,"text":"Core memory curated. Everything removed from core is in the searchable archive; the original snapshot is also recoverable."}))
}
pub fn history(db: &Db, run: &Run, args: &Value) -> Result<Value> {
    let c=db.0.lock().unwrap();
    private_valid(&c,run)?;
    let before=args["before"].as_i64().unwrap_or(i64::MAX);
    let mut items=c.prepare("SELECT rowid,id,created,committed,length(CAST(body AS BLOB)) FROM memory_snapshots WHERE bot_id=? AND invalidated=0 AND rowid<? ORDER BY rowid DESC LIMIT 9")?
        .query_map(params![run.bot_id,before],|r|Ok(json!({"cursor":r.get::<_,i64>(0)?,"snapshot_id":r.get::<_,String>(1)?,"created":r.get::<_,i64>(2)?,"committed":r.get::<_,bool>(3)?,"memory_bytes":r.get::<_,i64>(4)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
    let more=items.len()>8;items.truncate(8);
    Ok(json!({"next_before":if more {items.last().map(|v|v["cursor"].clone())} else {None},"items":items,"instructions":"Read an original with memory_read(snapshot_id,offset). Old memory is historical, not current authority. Invalidated or explicitly replaced archives are withheld."}))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (Db,Run) {
        let db=Db::open(":memory:").unwrap();
        let bot=crate::tests::bot(&db,"codex");
        db.queue(&bot.id,"Remember a lasting rule",0).unwrap();
        let run=db.claim_bot(&bot.id).unwrap().unwrap();
        (db,run)
    }
    fn full_snapshot(db:&Db,run:&Run) -> Value {
        let snap=snapshot(db,run).unwrap();
        let mut page=snap.clone();
        while let Some(offset)=page["next_offset"].as_u64() {
            page=read(db,run,&json!({"snapshot_id":snap["snapshot_id"],"offset":offset})).unwrap();
        }
        snap
    }
    fn all_memory(db:&Db,run:&Run,args:Value) -> String {
        let mut args=args;
        let mut out=String::new();
        loop {
            let page=read(db,run,&args).unwrap();out.push_str(page["memory"].as_str().unwrap());
            match page["next_offset"].as_u64(){Some(offset)=>args["offset"]=json!(offset),None=>break}
        }
        out
    }
    fn archive_bodies(db:&Db,bot:&str) -> Vec<String> {
        db.0.lock().unwrap().prepare("SELECT body FROM memory_archive WHERE bot_id=? AND status='active' ORDER BY id").unwrap()
            .query_map([bot],|r|r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    }
    fn dm_run(db:&Db,bot:&str,prompt:&str) -> Run {
        let open:Vec<String>=db.0.lock().unwrap().prepare("SELECT id FROM runs WHERE bot_id=? AND status='running'").unwrap()
            .query_map([bot],|r|r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        for id in open { db.finish(&id,"completed","","").unwrap(); }
        db.queue(bot,prompt,0).unwrap();
        db.claim_bot(bot).unwrap().unwrap()
    }
    #[test]
    fn curation_drops_blocks_into_a_searchable_archive_recalled_only_in_the_owner_dm() {
        let (db,run)=fixture();
        let rules="== STANDING RULE ==\nNever draft a client reply without reading the thread to its last message.";
        let detail=|n:usize| format!("== ENGAGEMENT {n} ==\nNessus scan {n} for Pioneer Bank finished; report filed under pioneer-{n}. {}","Receipt line. ".repeat(150));
        let mut core=rules.to_owned();
        for n in 0..14 { core=append(&core,&detail(n)); }
        assert!(core.len()>PRESSURE_BYTES);
        db.save_bot_text(&run.bot_id,"memory",&core,None).unwrap();
        remember(&db,&run,&json!({"mode":"append","text":"Prefer short Monday summaries."})).unwrap();
        assert_eq!(context(&db,&run).unwrap()["due"],true);
        let snap=full_snapshot(&db,&run);
        assert_eq!(snap["blocks"]["count"],16);
        assert!(compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"drop_blocks":[99]})).is_err());
        assert!(compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"drop_blocks":[1,1]})).is_err());
        let result=compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"drop_blocks":(1..15).collect::<Vec<_>>()})).unwrap();
        assert_eq!(result["saved"],true);assert_eq!(result["folded_count"],0);
        // The preference fit in core directly, as block 15, and stays there.
        assert_eq!(db.bot(&run.bot_id).unwrap().memory,append(rules,"Prefer short Monday summaries."));
        let archived=archive_bodies(&db,&run.bot_id);
        assert!(archived.iter().all(|b|b.len()<=ARCHIVE_GROUP_BYTES+4000));
        assert!(archived.join("\n\n").contains(detail(7).trim()));
        assert!(!archived.iter().any(|b|b.contains("Never draft")));
        let ask=dm_run(&db,&run.bot_id,"Where did the pioneer-7 report go?");
        let recalled=recall(&db,&ask).unwrap();
        assert!(recalled["relevant"][0]["text"].as_str().unwrap().contains("pioneer-7"));
        let hits=search(&db,&ask,&json!({"query":"Pioneer \"OR NEAR( * pioneer-3"})).unwrap();
        assert!(!hits["items"].as_array().unwrap().is_empty());
        let id=hits["items"][0]["archive_id"].as_i64().unwrap();
        assert!(read(&db,&ask,&json!({"archive_id":id})).unwrap()["memory"].as_str().unwrap().contains("Receipt line."));
        let mut shared=ask.clone();shared.chat_id="room".into();
        db.0.lock().unwrap().execute("UPDATE runs SET chat_id=? WHERE id=?",params![shared.chat_id,shared.id]).unwrap();
        assert!(recall(&db,&shared).unwrap().is_null());
        assert!(search(&db,&shared,&json!({"query":"pioneer"})).is_err());
        assert!(read(&db,&shared,&json!({"archive_id":id})).is_err());
    }
    #[test]
    fn archive_saves_become_notes_corrections_supersede_and_clears_withdraw_them() {
        let (db,run)=fixture();
        let mut shared=run.clone();shared.chat_id="room".into();
        db.0.lock().unwrap().execute("UPDATE runs SET chat_id=? WHERE id=?",params![shared.chat_id,shared.id]).unwrap();
        // Saves work from shared rooms, but the result shows nothing private there.
        let saved=remember(&db,&shared,&json!({"scope":"archive","mode":"append","text":"Client portal moved to portal.example.test"})).unwrap();
        assert_eq!(saved["scope"],"archive");assert_eq!(saved["note_ids"],json!([0]));assert!(saved["compress"].is_null());
        assert_eq!(db.bot(&run.bot_id).unwrap().memory,"");
        assert!(archive_bodies(&db,&run.bot_id).is_empty());
        // A legacy archive entry can still be corrected from the owner DM.
        let first=archive_insert(&db.0.lock().unwrap(),&run.bot_id,"Legacy portal detail","remember","").unwrap();
        assert!(remember(&db,&shared,&json!({"scope":"archive","text":"Portal moved again","replaces":first})).is_err());
        assert!(remember(&db,&shared,&json!({"scope":"archive","mode":"replace","text":"x"})).is_err());
        let dm=dm_run(&db,&run.bot_id,"Portal moved again");
        remember(&db,&dm,&json!({"scope":"archive","text":"Client portal moved to portal2.example.test","replaces":first})).unwrap();
        assert!(archive_bodies(&db,&run.bot_id).is_empty());
        assert_eq!(read(&db,&dm,&json!({"archive_id":first})).unwrap()["status"],"superseded");
        let notes=crate::memory_notes::context(&db,&dm).unwrap();
        assert_eq!(notes["total"],2);
        assert!(notes["items"][0].as_str().unwrap().ends_with("portal2.example.test"));
        assert_eq!(search(&db,&dm,&json!({"query":"portal2"})).unwrap()["notes"]["items"].as_array().unwrap().len(),1);
        // The owner editor lists notes (negative ids) and can delete them.
        let listed=owner_archive(&db,&run.bot_id,"portal2",0).unwrap();
        assert_eq!(listed["items"].as_array().unwrap().len(),1);
        owner_archive_remove(&db,&run.bot_id,listed["items"][0]["id"].as_i64().unwrap()).unwrap();
        assert_eq!(owner_archive(&db,&run.bot_id,"",0).unwrap()["total"],1);
        // An explicit clear of core withdraws notes with it.
        db.save_bot_text(&run.bot_id,"memory","Core",None).unwrap();
        db.save_bot_text(&run.bot_id,"memory","",None).unwrap();
        assert!(crate::memory_notes::context(&db,&dm_run(&db,&run.bot_id,"hi")).unwrap().is_null());
        // A source invalidation hides notes along with the base.
        let dm=dm_run(&db,&run.bot_id,"Quarantined detail");
        remember(&db,&dm,&json!({"scope":"archive","text":"Quarantined detail"})).unwrap();
        db.0.lock().unwrap().execute("INSERT INTO continuity_memory_guard VALUES(?,1)",[&run.bot_id]).unwrap();
        assert!(crate::memory_notes::context(&db,&dm).unwrap().is_null());
        assert!(search(&db,&dm,&json!({"query":"Quarantined"})).is_err());
    }
    #[test]
    fn upgrade_moves_stranded_pending_additions_into_the_archive_once() {
        let path=std::env::temp_dir().join(format!("kindred-memory-upgrade-{}.db",db::id()));
        let db=Db::open(path.to_str().unwrap()).unwrap();
        let worker=crate::tests::bot(&db,"codex");let quarantined=crate::tests::bot(&db,"codex");
        {
            let c=db.0.lock().unwrap();
            // Quarantine first: facts saved afterwards stay pending for reconstruction.
            c.execute("INSERT INTO continuity_memory_guard VALUES(?,1)",[&quarantined.id]).unwrap();
            for (bot,body) in [(&worker.id,"Scan 109 stops at 05:40"),(&worker.id,"Scan 109 stops at 05:40"),(&worker.id,"Burp relaunched 10/01"),(&quarantined.id,"Needs reconstruction")] {
                c.execute("INSERT INTO memory_overflow(bot_id,source_run,body,status,created) VALUES(?,'',?,'pending',1)",params![bot,body]).unwrap();
            }
            c.execute("DELETE FROM settings WHERE key='_memory_archive_v1'",[]).unwrap();
        }
        drop(db);
        let db=Db::open(path.to_str().unwrap()).unwrap();
        assert_eq!(archive_bodies(&db,&worker.id),vec!["Scan 109 stops at 05:40".to_owned(),"Burp relaunched 10/01".to_owned()]);
        assert_eq!(stats(&db.0.lock().unwrap(),&worker.id).unwrap().0,0);
        assert_eq!(stats(&db.0.lock().unwrap(),&quarantined.id).unwrap().0,1);
        assert!(archive_bodies(&db,&quarantined.id).is_empty());
        // Later core overflow stays pending for curation; the move never repeats.
        db.0.lock().unwrap().execute("INSERT INTO memory_overflow(bot_id,source_run,body,status,created) VALUES(?,'','Later rule','pending',2)",[&worker.id]).unwrap();
        drop(db);
        let db=Db::open(path.to_str().unwrap()).unwrap();
        assert_eq!(stats(&db.0.lock().unwrap(),&worker.id).unwrap().0,1);
        drop(db);
        for suffix in ["",".lock","-wal","-shm"] {let _=std::fs::remove_file(format!("{}{suffix}",path.display()));}
    }
    #[test]
    fn snapshots_from_older_servers_are_refreshed_to_include_pending_before_commit() {
        let (db,run)=fixture();
        db.save_bot_text(&run.bot_id,"memory",&"a".repeat(63000),None).unwrap();
        remember(&db,&run,&json!({"mode":"append","text":"Pending rule"})).unwrap();
        let rev=revision(&db.0.lock().unwrap(),&run.bot_id).unwrap();
        db.0.lock().unwrap().execute("INSERT INTO memory_snapshots(id,bot_id,revision,body,overflow_through,created) VALUES('legacy',?,?,?,1,0)",params![run.bot_id,rev,"a".repeat(63000)]).unwrap();
        db.0.lock().unwrap().execute("INSERT INTO memory_snapshot_reads VALUES('legacy',?,63000)",[&run.id]).unwrap();
        // Committing the base-only snapshot would mark the pending rule folded unseen.
        assert!(compact(&db,&run,&json!({"snapshot_id":"legacy","text":"Short"})).is_err());
        let snap=full_snapshot(&db,&run);
        assert_eq!(snap["snapshot_id"],"legacy");
        assert!(all_memory(&db,&run,json!({"snapshot_id":"legacy"})).ends_with("Pending rule"));
        compact(&db,&run,&json!({"snapshot_id":"legacy","drop_blocks":[0]})).unwrap();
        assert_eq!(db.bot(&run.bot_id).unwrap().memory,"Pending rule");
    }
    #[test]
    fn overflow_is_saved_then_folded_verbatim_with_recoverable_original_and_no_chat() {
        let (db,run)=fixture();
        let old="Keep rules.\n".repeat(5250);
        assert!(old.len()<db::BOT_MEMORY_MAX_BYTES);
        db.save_bot_text(&run.bot_id,"memory",&old,None).unwrap();
        let addition=format!("Never send a client email without review. {}","New responsibility. ".repeat(200));
        let messages:i64=db.0.lock().unwrap().query_row("SELECT count(*) FROM chat_messages",[],|r|r.get(0)).unwrap();
        let events:i64=db.0.lock().unwrap().query_row("SELECT count(*) FROM events",[],|r|r.get(0)).unwrap();
        let receipt=remember(&db,&run,&json!({"mode":"append","text":addition})).unwrap();
        assert_eq!(receipt["saved"],true);assert_eq!(receipt["pending_count"],1);
        assert_eq!(db.bot(&run.bot_id).unwrap().memory,old);
        assert!(all_memory(&db,&run,json!({})).ends_with(&addition));
        assert_eq!(context(&db,&run).unwrap()["due"],true);
        let snap=full_snapshot(&db,&run);
        assert_eq!(snapshot(&db,&run).unwrap()["snapshot_id"],snap["snapshot_id"]);
        let summary="Keep the owner's rules.";
        let result=compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"text":summary})).unwrap();
        assert_eq!(result["folded_count"],1);
        assert_eq!(db.bot(&run.bot_id).unwrap().memory,summary);
        // The snapshot held core plus the pending addition; both left core and
        // are retained verbatim in the archive.
        assert_eq!(all_memory(&db,&run,json!({"snapshot_id":snap["snapshot_id"]})),append(&old,&addition));
        let archived=archive_bodies(&db,&run.bot_id);
        assert!(archived.contains(&old.trim().to_owned()) && archived.contains(&addition.trim().to_owned()));
        assert_eq!(history(&db,&run,&json!({})).unwrap()["items"][0]["committed"],true);
        assert_eq!(db.0.lock().unwrap().query_row("SELECT count(*) FROM chat_messages",[],|r|r.get::<_,i64>(0)).unwrap(),messages);
        assert_eq!(db.0.lock().unwrap().query_row("SELECT count(*) FROM events",[],|r|r.get::<_,i64>(0)).unwrap(),events);
        assert!(compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"text":"Again"})).is_err());
    }
    #[test]
    fn unread_pages_and_concurrent_writes_reject_without_losing_pending_facts() {
        let (db,run)=fixture();
        db.save_bot_text(&run.bot_id,"memory",&"é".repeat(31000),None).unwrap();
        let snap=snapshot(&db,&run).unwrap();
        assert!(compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"text":"Compact"})).is_err());
        read(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"offset":56000})).unwrap();
        assert!(compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"text":"Compact"})).is_err());
        assert!(read(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"offset":1})).is_err());
        let snap=full_snapshot(&db,&run);
        let addition="New permanent rule. ".repeat(300);
        remember(&db,&run,&json!({"mode":"append","text":addition})).unwrap();
        assert!(compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"text":"Compact"})).is_err());
        assert!(all_memory(&db,&run,json!({})).ends_with(&addition));
        let snap=full_snapshot(&db,&run);
        db.save_bot_text(&run.bot_id,"memory","Owner edited the visible base",None).unwrap();
        assert!(compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"text":"Compact"})).is_err());
        assert!(all_memory(&db,&run,json!({})).ends_with(&addition));
        // The editor cannot silently discard unseen pending facts; clear is explicit.
        // Cover non-editor writers too (sync or older clients can update bots).
        db.0.lock().unwrap().execute("UPDATE bots SET memory='' WHERE id=?",[&run.bot_id]).unwrap();
        assert_eq!(all_memory(&db,&run,json!({})),"");
        assert!(read(&db,&run,&json!({"snapshot_id":snap["snapshot_id"]})).is_err());
        assert_eq!(context(&db,&run).unwrap()["pending_count"],0);
    }
    #[test]
    fn source_invalidation_quarantines_archives_even_after_reconstruction() {
        let (db,run)=fixture();
        db.save_bot_text(&run.bot_id,"memory",&"private fact ".repeat(4800),None).unwrap();
        let snap=full_snapshot(&db,&run);
        remember(&db,&run,&json!({"mode":"append","text":"new fact ".repeat(1000)})).unwrap();
        db.0.lock().unwrap().execute("INSERT INTO continuity_memory_guard VALUES(?,1)",[&run.bot_id]).unwrap();
        assert!(compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"text":"Compact"})).is_err());
        assert!(read(&db,&run,&json!({})).is_err());
        remember(&db,&run,&json!({"mode":"replace","text":"Rebuilt from retained sources"})).unwrap();
        assert_eq!(all_memory(&db,&run,json!({})),"Rebuilt from retained sources");
        assert!(read(&db,&run,&json!({"snapshot_id":snap["snapshot_id"]})).is_err());
        assert!(history(&db,&run,&json!({})).unwrap()["items"].as_array().unwrap().is_empty());
    }
    #[test]
    fn invalidated_base_does_not_block_new_facts_or_leak_old_memory() {
        let (db,run)=fixture();
        db.save_bot_text(&run.bot_id,"memory","Quarantined old claim",None).unwrap();
        db.0.lock().unwrap().execute("INSERT INTO continuity_memory_guard VALUES(?,1)",[&run.bot_id]).unwrap();
        for _ in 0..2 {
            let result=remember(&db,&run,&json!({"mode":"append","text":"New verified completion"})).unwrap();
            assert_eq!(result["saved"],true);assert_eq!(result["base_invalidated"],true);assert_eq!(result["pending_count"],1);
        }
        assert!(read(&db,&run,&json!({})).is_err());
        assert_eq!(read(&db,&run,&json!({"pending_only":true})).unwrap()["memory"],"New verified completion");
        let ctx=context(&db,&run).unwrap();
        assert_eq!(ctx["reconstruction_needed"],true);assert!(!ctx.to_string().contains("Quarantined old claim"));
        // An explicit same-text replacement still clears the guard; pending
        // additions remain verbatim, and invalid old snapshots stay invalid.
        remember(&db,&run,&json!({"mode":"replace","text":"Quarantined old claim"})).unwrap();
        assert_eq!(all_memory(&db,&run,json!({})),"Quarantined old claim\n\nNew verified completion");
        assert_ne!(context(&db,&run).unwrap()["invalidated"],true);
    }
    #[test]
    fn pending_recovery_obeys_private_scope_and_subsequent_invalidation() {
        let (db,run)=fixture();
        db.0.lock().unwrap().execute("INSERT INTO continuity_memory_guard VALUES(?,1)",[&run.bot_id]).unwrap();
        remember(&db,&run,&json!({"mode":"append","text":"Fresh fact"})).unwrap();
        let mut shared=run.clone();shared.chat_id="room".into();
        assert!(read(&db,&shared,&json!({"pending_only":true})).is_err());
        assert!(context(&db,&shared).unwrap().is_null());
        assert!(read(&db,&run,&json!({"pending_only":true,"snapshot_id":"archive"})).is_err());
        db.0.lock().unwrap().execute("UPDATE continuity_memory_guard SET invalidated=1 WHERE bot_id=?",[&run.bot_id]).unwrap();
        assert_eq!(read(&db,&run,&json!({"pending_only":true})).unwrap()["memory"],"");
    }
    #[test]
    fn shared_rooms_cannot_read_private_memory_but_can_save_without_disclosure() {
        let (db,run)=fixture();
        db.save_bot_text(&run.bot_id,"memory",&"secret private preference ".repeat(2400),None).unwrap();
        let snap=full_snapshot(&db,&run);
        let mut shared=run.clone();shared.chat_id="room".into();
        db.0.lock().unwrap().execute("UPDATE runs SET chat_id=? WHERE id=?",params![shared.chat_id,shared.id]).unwrap();
        assert!(read(&db,&shared,&json!({})).is_err());
        assert!(snapshot(&db,&shared).is_err());
        assert!(history(&db,&shared,&json!({})).is_err());
        assert!(compact(&db,&shared,&json!({"snapshot_id":snap["snapshot_id"],"text":"Compact"})).is_err());
        assert!(context(&db,&shared).unwrap().is_null());
        let receipt=remember(&db,&shared,&json!({"mode":"append","text":"New public assignment ".repeat(100)})).unwrap();
        assert_eq!(receipt["saved"],true);
        assert!(!receipt.to_string().contains("secret private preference"));
        assert!(remember(&db,&shared,&json!({"mode":"replace","text":"Replace"})).is_err());
    }
    #[test]
    fn oversized_draft_edits_preserve_facts_pending_data_and_reject_stale_or_ambiguous_edits() {
        let (db,run)=fixture();let old="Old retained archive. ".repeat(2800);
        db.save_bot_text(&run.bot_id,"memory",&old,None).unwrap();
        remember(&db,&run,&json!({"mode":"append","text":"New correction must remain verbatim. ".repeat(100)})).unwrap();
        let snap=full_snapshot(&db,&run);
        let fact="Never send without approval. Client review is Friday.";
        let filler="Historical procedure. ".repeat(2000);
        let proposal=format!("{fact}\n{filler}");
        let draft=compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"text":proposal})).unwrap();
        assert_eq!(draft["saved"],false);assert_eq!(draft["draft_bytes"],proposal.trim().len());
        assert_eq!(db.bot(&run.bot_id).unwrap().memory,old);
        let mut edit=json!({"snapshot_id":snap["snapshot_id"],"draft_id":draft["draft_id"],"edits":[{"find":"Historical procedure.","replace":""}]});
        assert!(compact(&db,&run,&edit).is_err()); // ambiguous edit changes nothing
        edit["edits"]=json!([{"find":filler.trim_end(),"replace":"Older procedures remain in the original archive."}]);
        let wrong=json!({"snapshot_id":snap["snapshot_id"],"draft_id":"stale","edits":edit["edits"]});
        assert!(compact(&db,&run,&wrong).is_err());
        let saved=compact(&db,&run,&edit).unwrap();assert_eq!(saved["saved"],true);
        let memory=db.bot(&run.bot_id).unwrap().memory;assert!(memory.starts_with(fact));
        assert!(archive_bodies(&db,&run.bot_id).iter().any(|b|b.contains("New correction must remain verbatim.")));
        assert!(all_memory(&db,&run,json!({"snapshot_id":snap["snapshot_id"]})).starts_with(old.trim()));
        assert!(compact(&db,&run,&edit).is_err());
        assert_eq!(db.0.lock().unwrap().query_row("SELECT count(*) FROM memory_compaction_drafts",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    }
    #[test]
    fn draft_cannot_bypass_source_revision_or_page_coverage() {
        let (db,run)=fixture();db.save_bot_text(&run.bot_id,"memory",&"é".repeat(31000),None).unwrap();
        let partial=snapshot(&db,&run).unwrap();let proposal="ü".repeat(21000);
        assert!(compact(&db,&run,&json!({"snapshot_id":partial["snapshot_id"],"text":proposal})).is_err());
        let snap=full_snapshot(&db,&run);let draft=compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"text":proposal})).unwrap();
        assert_eq!(draft["draft_bytes"],42000);assert_eq!(draft["reduce_by_at_least"],42000-COMPACT_BYTES);
        remember(&db,&run,&json!({"mode":"append","text":"A newer correction"})).unwrap();
        assert!(compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"draft_id":draft["draft_id"],"edits":[{"find":proposal,"replace":"Rules preserved"}]})).is_err());
        assert!(all_memory(&db,&run,json!({})).contains("A newer correction"));
    }
    #[test]
    fn failed_or_oversized_compaction_does_not_destroy_saved_additions() {
        let (db,run)=fixture();
        db.save_bot_text(&run.bot_id,"memory",&"x".repeat(63000),None).unwrap();
        let receipt=remember(&db,&run,&json!({"mode":"append","text":"y".repeat(64000)})).unwrap();
        assert_eq!(receipt["pending_count"],1);
        let snap=full_snapshot(&db,&run);
        assert!(compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"text":""})).is_err());
        let draft=compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"text":"z".repeat(COMPACT_BYTES+1)})).unwrap();
        assert_eq!(draft["saved"],false);assert_eq!(draft["reduce_by_at_least"],1);
        assert_eq!(db.bot(&run.bot_id).unwrap().memory,"x".repeat(63000));
        let result=compact(&db,&run,&json!({"snapshot_id":snap["snapshot_id"],"text":"Retained base"})).unwrap();
        assert_eq!(result["pending_count"],0);
        assert_eq!(all_memory(&db,&run,json!({})),"Retained base");
        assert!(archive_bodies(&db,&run.bot_id).contains(&"y".repeat(64000)));
    }
    #[test]
    fn snapshot_and_pending_survive_restart_but_page_coverage_must_be_reestablished_for_new_run() {
        let path=std::env::temp_dir().join(format!("kindred-memory-maintenance-{}.db",db::id()));
        let db=Db::open(path.to_str().unwrap()).unwrap();
        let bot=crate::tests::bot(&db,"codex");
        db.queue(&bot.id,"Remember",0).unwrap();let run=db.claim_bot(&bot.id).unwrap().unwrap();
        db.save_bot_text(&run.bot_id,"memory",&"a".repeat(63000),None).unwrap();
        remember(&db,&run,&json!({"mode":"append","text":"b".repeat(2000)})).unwrap();
        let snap=full_snapshot(&db,&run);drop(db);
        let reopened=Db::open(path.to_str().unwrap()).unwrap();
        assert_eq!(context(&reopened,&run).unwrap()["pending_count"],1);
        assert_eq!(snapshot(&reopened,&run).unwrap()["snapshot_id"],snap["snapshot_id"]);
        reopened.queue(&bot.id,"Continue",0).unwrap();let next=reopened.claim_bot(&bot.id).unwrap().unwrap();
        assert!(compact(&reopened,&next,&json!({"snapshot_id":snap["snapshot_id"],"text":"Retained"})).is_err());
        full_snapshot(&reopened,&next);
        assert_eq!(compact(&reopened,&next,&json!({"snapshot_id":snap["snapshot_id"],"text":"Retained"})).unwrap()["folded_count"],1);
        drop(reopened);
        for suffix in ["",".lock","-wal","-shm"] {let _=std::fs::remove_file(format!("{}{suffix}",path.display()));}
    }
    #[test]
    fn transfer_restores_pending_and_archives_without_import_trigger_collisions() {
        for invalidated in [false,true] {
            let (db,run)=fixture();
            db.save_bot_text(&run.bot_id,"memory",&"a".repeat(63000),None).unwrap();
            remember(&db,&run,&json!({"mode":"append","text":"b".repeat(2000)})).unwrap();
            remember(&db,&run,&json!({"mode":"append","scope":"archive","text":"Archived engagement detail"})).unwrap();
            let snap=full_snapshot(&db,&run);
            if invalidated { db.0.lock().unwrap().execute("INSERT INTO continuity_memory_guard VALUES(?,1)",[&run.bot_id]).unwrap(); }
            db.finish(&run.id,"completed","","").unwrap();
            let rev=revision(&db.0.lock().unwrap(),&run.bot_id).unwrap();
            let package=db.prepare_transfer(&db::id(),"Fixture").unwrap();
            let destination=Db::open(":memory:").unwrap();
            destination.import_transfer(&package).unwrap();
            assert_eq!(revision(&destination.0.lock().unwrap(),&run.bot_id).unwrap(),rev);
            if invalidated {
                assert!(read(&destination,&run,&json!({"snapshot_id":snap["snapshot_id"]})).is_err());
                assert!(archive_bodies(&destination,&run.bot_id).is_empty());
                destination.save_bot_text(&run.bot_id,"memory","Rebuilt",None).unwrap();
                assert!(read(&destination,&run,&json!({"snapshot_id":snap["snapshot_id"]})).is_err());
                assert_eq!(all_memory(&destination,&run,json!({})),"Rebuilt");
            } else {
                assert_eq!(context(&destination,&run).unwrap()["pending_count"],1);
                assert_eq!(all_memory(&destination,&run,json!({"snapshot_id":snap["snapshot_id"]})),append(&"a".repeat(63000),&"b".repeat(2000)));
                assert_eq!(search(&destination,&run,&json!({"query":"engagement"})).unwrap()["notes"]["items"].as_array().unwrap().len(),1);
            }
        }
    }
    #[test]
    fn deleting_a_bot_removes_its_private_memory_records() {
        let db=Db::open(":memory:").unwrap();
        let bot=crate::tests::bot(&db,"codex");
        db.save_bot_text(&bot.id,"memory","Private preference",None).unwrap();
        let c=db.0.lock().unwrap();
        c.execute("INSERT INTO memory_overflow(bot_id,source_run,body,status,created) VALUES(?,'','Private addition','pending',0)",[&bot.id]).unwrap();
        c.execute("INSERT INTO memory_snapshots(id,bot_id,revision,body,overflow_through,created) VALUES('fixture',?,0,'Original',0,0)",[&bot.id]).unwrap();
        c.execute("INSERT INTO memory_snapshot_reads VALUES('fixture','fixture',8)",[]).unwrap();
        archive_insert(&c,&bot.id,"Private archived detail","remember","").unwrap();
        c.execute("DELETE FROM bots WHERE id=?",[&bot.id]).unwrap();
        assert_eq!(c.query_row("SELECT count(*) FROM memory_archive_fts WHERE memory_archive_fts MATCH 'archived'",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        for table in ["memory_versions","memory_overflow","memory_snapshots","memory_snapshot_reads","memory_archive"] {
            assert_eq!(c.query_row(&format!("SELECT count(*) FROM {table}"),[],|r|r.get::<_,i64>(0)).unwrap(),0);
        }
    }
}
