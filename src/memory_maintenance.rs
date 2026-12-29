//! Durable memory. Every save becomes OptMem-style notes (`memory_notes`), whose
//! bounded view is the only memory in an owner-DM prompt. The legacy core text
//! (`bots.memory`) is converted into notes and left empty; the older archive
//! stays searchable and is recalled by relevance inside the same budget. No
//! background inference or chat.
use crate::db::{self, Db, Run};
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

const PAGE_BYTES: usize = 8_000;
const EXCERPT_BYTES: usize = 1_500;
const RECALL_BYTES: usize = 3_000;
const RECENT_BYTES: usize = 1_000;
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
    // Converting core text into notes empties it; that is not an owner clear.
    // Writing core text no longer lifts a quarantine either: only an explicit
    // reconstruction or clear does (continuity recreates this trigger first).
    c.execute_batch("CREATE TABLE IF NOT EXISTS memory_absorbing(bot_id TEXT PRIMARY KEY);
      DROP TRIGGER IF EXISTS continuity_memory_replaced;
      DROP TRIGGER IF EXISTS memory_cleared;
      CREATE TRIGGER memory_cleared AFTER UPDATE OF memory ON bots WHEN old.memory<>new.memory AND trim(new.memory)=''
        AND NOT EXISTS(SELECT 1 FROM memory_absorbing WHERE bot_id=new.id) BEGIN
        UPDATE memory_overflow SET status='superseded' WHERE bot_id=new.id AND status='pending';
        UPDATE memory_snapshots SET invalidated=1 WHERE bot_id=new.id;
      END;
      DROP TRIGGER IF EXISTS memory_archive_cleared;
      CREATE TRIGGER memory_archive_cleared AFTER UPDATE OF memory ON bots WHEN old.memory<>new.memory AND trim(new.memory)=''
        AND NOT EXISTS(SELECT 1 FROM memory_absorbing WHERE bot_id=new.id) BEGIN
        UPDATE memory_archive SET status='cleared' WHERE bot_id=new.id AND status='active';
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
fn stats(c: &Connection, bot: &str) -> Result<(usize,usize)> {
    let (count,bytes):(i64,i64)=c.query_row("SELECT count(*),COALESCE(sum(length(CAST(body AS BLOB))),0) FROM memory_overflow WHERE bot_id=? AND status='pending'", [bot], |r| Ok((r.get(0)?,r.get(1)?)))?;
    Ok((count as usize,bytes as usize))
}

/// The owner saved memory text from the editor: an empty save is an explicit
/// clear of everything remembered; any other text becomes notes.
pub fn owner_saved(c: &Connection, bot: &str, value: &str) -> Result<()> {
    if value.trim().is_empty() { return clear_all(c, bot); }
    c.execute("INSERT INTO memory_versions VALUES(?,1) ON CONFLICT(bot_id) DO UPDATE SET revision=revision+1", [bot])?;
    absorb(c, bot)?;
    Ok(())
}

/// Explicit owner clear. Never resurrects old facts.
pub fn clear_all(c: &Connection, bot: &str) -> Result<()> {
    crate::memory_notes::clear(c, bot)?;
    c.execute("UPDATE memory_archive SET status='cleared' WHERE bot_id=? AND status='active'", [bot])?;
    c.execute("UPDATE memory_overflow SET status='superseded' WHERE bot_id=? AND status='pending'", [bot])?;
    c.execute("UPDATE memory_snapshots SET invalidated=1 WHERE bot_id=?", [bot])?;
    c.execute("DELETE FROM continuity_memory_guard WHERE bot_id=?", [bot])?;
    c.execute("INSERT INTO memory_versions VALUES(?,1) ON CONFLICT(bot_id) DO UPDATE SET revision=revision+1", [bot])?;
    Ok(())
}

/// Empty the legacy core text without the triggers treating it as a clear.
fn empty_core(c: &Connection, bot: &str) -> Result<()> {
    c.execute("INSERT OR IGNORE INTO memory_absorbing VALUES(?)", [bot])?;
    c.execute("UPDATE bots SET memory='' WHERE id=?", [bot])?;
    c.execute("DELETE FROM memory_absorbing WHERE bot_id=?", [bot])?;
    Ok(())
}

/// Notes are the only memory. Core text (from older servers, imports or the
/// editor) and additions that waited while core was full become notes, in
/// that order. The original core is kept as a committed history snapshot.
/// Quarantined memory is left for reconstruction.
pub fn absorb(c: &Connection, bot: &str) -> Result<usize> {
    if invalid(c, bot)? { return Ok(0); }
    let core = current(c, bot)?;
    let waiting = pending(c, bot)?;
    if core.trim().is_empty() && waiting.is_empty() { return Ok(0); }
    c.execute_batch("SAVEPOINT memory_absorb")?;
    let result = (|| -> Result<usize> {
        let mut text = crate::memory_notes::document_lines(&core);
        for (_, body) in &waiting { text.push('\n'); text.push_str(body); }
        let saved = if text.trim().is_empty() { 0 } else { crate::memory_notes::save_all(c, bot, "", &text)?.len() };
        if !core.is_empty() {
            c.execute("INSERT OR IGNORE INTO memory_snapshots(id,bot_id,revision,body,overflow_through,created,committed) VALUES(?,?,?,?,0,?,1)",
                params![db::id(), bot, revision(c, bot)?, core, db::now()])?;
            empty_core(c, bot)?;
        }
        c.execute("UPDATE memory_overflow SET status='folded' WHERE bot_id=? AND status='pending'", [bot])?;
        Ok(saved)
    })();
    match result {
        Ok(n) => { c.execute_batch("RELEASE memory_absorb")?; Ok(n) }
        Err(e) => { c.execute_batch("ROLLBACK TO memory_absorb; RELEASE memory_absorb")?; Err(e) }
    }
}
pub fn absorb_all(c: &Connection) -> Result<()> {
    let bots: Vec<String> = c.prepare("SELECT id FROM bots WHERE trim(memory)<>'' OR id IN (SELECT bot_id FROM memory_overflow WHERE status='pending')")?
        .query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    for bot in bots { absorb(c, &bot)?; }
    Ok(())
}
pub fn absorb_bot(db: &Db, bot: &str) -> Result<()> {
    absorb(&db.0.lock().unwrap(), bot).map(|_| ())
}

/// Every save becomes one-line notes (OptMem). Notes are append-only: a
/// correction is a newer note, or `replaces` retires an older archive entry.
pub fn remember(db: &Db, run: &Run, args: &Value) -> Result<Value> {
    let proposed=args["text"].as_str().ok_or_else(||anyhow::anyhow!("Missing memory text"))?;
    ensure!(proposed.len()<=db::BOT_MEMORY_MAX_BYTES,"Each memory save is limited to 64,000 UTF-8 bytes; split larger additions into meaningful facts");
    let mode=args.get("mode").map(|v|v.as_str().unwrap_or("")).unwrap_or("legacy");
    ensure!(matches!(mode,"legacy"|"append"|"replace"),"Memory mode must be append or replace");
    ensure!(mode!="replace" || private(run),"Memory replacement requires your owner DM. Use mode=append here");
    let scope=args.get("scope").and_then(Value::as_str).unwrap_or("core");
    ensure!(matches!(scope,"core"|"archive"),"Memory scope must be core or archive");
    ensure!(!proposed.trim().is_empty(),"Memory addition must not be empty");
    let mut c=db.0.lock().unwrap();
    let tx=c.transaction()?;
    valid_session(&tx,run)?;
    let quarantined=invalid(&tx,&run.bot_id)?;
    let replaces=args.get("replaces").filter(|v|!v.is_null());
    if let Some(old)=replaces {
        // Archive ids are only visible in the owner DM, so only it can correct them.
        ensure!(private(run),"Correcting archived memory requires your owner DM");
        ensure!(!quarantined,"Private memory is invalidated; save the new fact without replaces");
        let old=old.as_i64().ok_or_else(||anyhow::anyhow!("replaces must be an archive_id"))?;
        ensure!(tx.execute("UPDATE memory_archive SET status='superseded' WHERE id=? AND bot_id=? AND status='active'",params![old,run.bot_id])?==1,"Archived memory {old} is unavailable");
    }
    let reconstructed=quarantined && mode=="replace";
    if reconstructed {
        // The quarantined base is withdrawn; facts saved since then are kept.
        tx.execute("INSERT INTO memory_archive(bot_id,body,origin,source_run,status,created) SELECT id,memory,'core','','withdrawn',? FROM bots WHERE id=? AND trim(memory)<>''",params![db::now(),run.bot_id])?;
        empty_core(&tx,&run.bot_id)?;
        crate::memory_notes::withdraw_quarantined(&tx,&run.bot_id)?;
        tx.execute("DELETE FROM continuity_memory_guard WHERE bot_id=?",[&run.bot_id])?;
        tx.execute("INSERT INTO memory_versions VALUES(?,1) ON CONFLICT(bot_id) DO UPDATE SET revision=revision+1",[&run.bot_id])?;
    }
    absorb(&tx,&run.bot_id)?;
    let ids=crate::memory_notes::save(&tx,&run.bot_id,&run.id,proposed)?;
    let compress=crate::memory_notes::next(&tx,run)?;
    tx.commit()?;
    Ok(json!({"saved":true,"note_ids":ids,"reconstructed":reconstructed,"compress":compress,
        "text":if ids.is_empty() {"Already remembered; nothing new to save."} else if quarantined && !reconstructed {"Memory saved as notes. Older private memory is still quarantined; reconstruct it in your owner DM."} else {"Memory saved as notes."}}))
}

/// Owner-DM maintenance: only quarantine needs attention now.
pub fn context(db: &Db, run: &Run) -> Result<Value> {
    if !private(run) { return Ok(Value::Null); }
    let c=db.0.lock().unwrap();
    if !crate::continuity::store::session_valid(&c,&run.id)? { return Ok(json!({"invalidated":true,"instructions":"Source history changed during this turn. Rebuild context before saving memory."})); }
    if !invalid(&c,&run.bot_id)? { return Ok(Value::Null); }
    let (count,bytes)=stats(&c,&run.bot_id)?;
    let text=pending(&c,&run.bot_id)?.into_iter().map(|(_,body)|body).collect::<Vec<_>>().join("\n\n");
    Ok(json!({"invalidated":true,"reconstruction_needed":true,"pending_count":count,"pending_bytes":bytes,"pending_additions":crate::runtime::bounded(&text,PAGE_BYTES),"pending_shortened":text.len()>PAGE_BYTES,"instructions":"Your memory is quarantined because its sources changed; notes saved since then are kept. Keep saving new facts with remember. Rebuild what still holds from current permitted messages, notes and receipts, then save it with remember(mode=replace), which withdraws the quarantined notes. Do not read invalid archives, infer missing work never happened, or ask the owner to repeat retained facts."}))
}

fn archive_count(c: &Connection, bot: &str) -> Result<i64> {
    Ok(c.query_row("SELECT count(*) FROM memory_archive WHERE bot_id=? AND status='active'",[bot],|r|r.get(0))?)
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
    Ok(json!({"archive_entries":total,"relevant":relevant,"recent":recent,"instructions":"Older archived memory matched to this request. Search more with memory_search; read a full entry with memory_read(archive_id). Historical context: newer notes, corrections and live state win."}))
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
    absorb(&c,bot)?;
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
        let text=pending(&c,&run.bot_id)?.into_iter().map(|(_,body)|body).collect::<Vec<_>>().join("\n\n");
        let mut out=page(&text,offset(args)?)?;
        out["pending_only"]=json!(true);
        out["base_invalidated"]=json!(invalid(&c,&run.bot_id)?);
        return Ok(out);
    }
    private_valid(&c,run)?;
    if let Some(id)=args["archive_id"].as_i64() {
        let (body,status,created,replaced_by):(String,String,i64,Option<i64>)=c.query_row("SELECT body,status,created,replaced_by FROM memory_archive WHERE id=? AND bot_id=? AND status IN ('active','superseded')",params![id,run.bot_id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional()?.ok_or_else(||anyhow::anyhow!("Archived memory is unavailable"))?;
        let mut out=page(&body,offset(args)?)?;
        out["archive_id"]=json!(id);out["status"]=json!(status);out["created"]=json!(created);out["replaced_by"]=json!(replaced_by);
        return Ok(out);
    }
    if let Some(id)=args["snapshot_id"].as_str() {
        let body=c.query_row("SELECT body FROM memory_snapshots WHERE id=? AND bot_id=? AND invalidated=0",params![id,run.bot_id],|r|r.get::<_,String>(0)).optional()?.ok_or_else(||anyhow::anyhow!("Memory snapshot is unavailable or invalidated"))?;
        let mut out=page(&body,offset(args)?)?;
        out["snapshot_id"]=json!(id);
        return Ok(out);
    }
    absorb(&c,&run.bot_id)?;
    Ok(crate::memory_notes::view(&c,&run.bot_id,crate::memory_notes::VIEW_TOKENS)?)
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
    fn archive_bodies(db:&Db,bot:&str) -> Vec<String> {
        db.0.lock().unwrap().prepare("SELECT body FROM memory_archive WHERE bot_id=? AND status='active' ORDER BY id").unwrap()
            .query_map([bot],|r|r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    }
    fn archive_insert(c:&Connection,bot:&str,body:&str) -> i64 {
        c.execute("INSERT INTO memory_archive(bot_id,body,origin,source_run,status,created) VALUES(?,?,'remember','','active',?)",params![bot,body,db::now()]).unwrap();
        c.last_insert_rowid()
    }
    fn notes(db:&Db,bot:&str) -> Vec<String> {
        db.0.lock().unwrap().prepare("SELECT body FROM memory_notes WHERE bot_id=? ORDER BY idx").unwrap()
            .query_map([bot],|r|r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap()
    }
    fn dm_run(db:&Db,bot:&str,prompt:&str) -> Run {
        db.0.lock().unwrap().execute("UPDATE runs SET status='completed' WHERE bot_id=? AND status='running'",[bot]).unwrap();
        db.queue(bot,prompt,0).unwrap();
        db.claim_bot(bot).unwrap().unwrap()
    }
    /// Core text written the way older servers did, bypassing the editor.
    fn legacy_core(db:&Db,bot:&str,text:&str) {
        db.0.lock().unwrap().execute("UPDATE bots SET memory=? WHERE id=?",params![text,bot]).unwrap();
    }

    #[test]
    fn core_memory_becomes_notes_once_keeping_headings_pending_facts_and_a_recoverable_original() {
        let path=std::env::temp_dir().join(format!("kindred-memory-absorb-{}.db",db::id()));
        let db=Db::open(path.to_str().unwrap()).unwrap();
        let bot=crate::tests::bot(&db,"codex");
        let core="# Standing rules\n- Never send email without approval.\n- Prefer short Monday summaries.\n\nKey people:\n- Dana runs finance\n\n**Clients**\nAcme renewal due 2027-01-15";
        legacy_core(&db,&bot.id,core);
        archive_insert(&db.0.lock().unwrap(),&bot.id,"Legacy archived detail");
        db.0.lock().unwrap().execute("INSERT INTO memory_overflow(bot_id,source_run,body,status,created) VALUES(?,'','Waiting fact','pending',1)",[&bot.id]).unwrap();
        drop(db);
        let db=Db::open(path.to_str().unwrap()).unwrap();
        assert_eq!(notes(&db,&bot.id),vec!["Standing rules: Never send email without approval.","Standing rules: Prefer short Monday summaries.","Key people: Dana runs finance","Clients: Acme renewal due 2027-01-15","Waiting fact"]);
        assert_eq!(db.bot(&bot.id).unwrap().memory,"");
        assert_eq!(stats(&db.0.lock().unwrap(),&bot.id).unwrap().0,0);
        // Emptying core during conversion is not a clear: the archive stays.
        assert_eq!(archive_bodies(&db,&bot.id),vec!["Legacy archived detail".to_owned()]);
        let original:String=db.0.lock().unwrap().query_row("SELECT body FROM memory_snapshots WHERE bot_id=? AND committed=1",[&bot.id],|r|r.get(0)).unwrap();
        assert_eq!(original,core);
        drop(db);
        let db=Db::open(path.to_str().unwrap()).unwrap();
        assert_eq!(notes(&db,&bot.id).len(),5);
        drop(db);
        for suffix in ["",".lock","-wal","-shm"] {let _=std::fs::remove_file(format!("{}{suffix}",path.display()));}
    }

    #[test]
    fn every_save_becomes_notes_from_any_room_and_the_owner_editor_adds_or_clears_them() {
        let (db,run)=fixture();
        let mut shared=run.clone();shared.chat_id="room".into();
        db.0.lock().unwrap().execute("UPDATE runs SET chat_id=? WHERE id=?",params![shared.chat_id,shared.id]).unwrap();
        // Saves work from shared rooms, but the result shows nothing private there.
        let saved=remember(&db,&shared,&json!({"mode":"append","text":"Client portal moved to portal.example.test"})).unwrap();
        assert_eq!(saved["note_ids"],json!([0]));assert!(saved["compress"].is_null());
        let saved=remember(&db,&shared,&json!({"scope":"archive","text":"Client portal moved to portal.example.test"})).unwrap();
        assert_eq!(saved["note_ids"],json!([]));
        assert_eq!(db.bot(&run.bot_id).unwrap().memory,"");
        // A legacy archive entry can still be corrected from the owner DM.
        let first=archive_insert(&db.0.lock().unwrap(),&run.bot_id,"Legacy portal detail");
        assert!(remember(&db,&shared,&json!({"text":"Portal moved again","replaces":first})).is_err());
        assert!(remember(&db,&shared,&json!({"mode":"replace","text":"x"})).is_err());
        let dm=dm_run(&db,&run.bot_id,"Portal moved again");
        remember(&db,&dm,&json!({"text":"Client portal moved to portal2.example.test","replaces":first})).unwrap();
        assert!(archive_bodies(&db,&run.bot_id).is_empty());
        assert_eq!(read(&db,&dm,&json!({"archive_id":first})).unwrap()["status"],"superseded");
        let view=read(&db,&dm,&json!({})).unwrap();
        assert_eq!(view["total"],2);
        assert!(view["items"][0].as_str().unwrap().ends_with("portal2.example.test"));
        assert_eq!(search(&db,&dm,&json!({"query":"portal2"})).unwrap()["notes"]["items"].as_array().unwrap().len(),1);
        // The owner editor adds notes, lists them (negative ids) and deletes them.
        db.save_bot_text(&run.bot_id,"memory","Owner added rule\nSecond owner rule",Some("")).unwrap();
        assert_eq!(db.bot(&run.bot_id).unwrap().memory,"");
        assert_eq!(notes(&db,&run.bot_id).len(),4);
        let listed=owner_archive(&db,&run.bot_id,"portal2",0).unwrap();
        assert_eq!(listed["items"].as_array().unwrap().len(),1);
        owner_archive_remove(&db,&run.bot_id,listed["items"][0]["id"].as_i64().unwrap()).unwrap();
        assert_eq!(owner_archive(&db,&run.bot_id,"",0).unwrap()["total"],3);
        // An explicit empty save clears everything, even when core is already empty.
        archive_insert(&db.0.lock().unwrap(),&run.bot_id,"Another legacy detail");
        db.save_bot_text(&run.bot_id,"memory","",Some("")).unwrap();
        assert!(notes(&db,&run.bot_id).is_empty());
        assert!(archive_bodies(&db,&run.bot_id).is_empty());
        assert!(crate::memory_notes::context(&db,&dm,16000).unwrap().is_null());
    }

    #[test]
    fn quarantine_hides_notes_keeps_new_facts_and_reconstruction_withdraws_the_old_ones() {
        let (db,run)=fixture();
        remember(&db,&run,&json!({"text":"Old claim from deleted messages"})).unwrap();
        // Core written by an older server, then quarantined: it is not absorbed.
        legacy_core(&db,&run.bot_id,"Quarantined core claim");
        db.0.lock().unwrap().execute("INSERT INTO continuity_memory_guard VALUES(?,1)",[&run.bot_id]).unwrap();
        for _ in 0..2 { assert_eq!(remember(&db,&run,&json!({"mode":"append","text":"New verified completion"})).unwrap()["saved"],true); }
        assert!(read(&db,&run,&json!({})).is_err());
        assert!(search(&db,&run,&json!({"query":"claim"})).is_err());
        assert!(crate::memory_notes::context(&db,&run,16000).unwrap().is_null());
        let ctx=context(&db,&run).unwrap();
        assert_eq!(ctx["reconstruction_needed"],true);assert!(!ctx.to_string().contains("claim"));
        remember(&db,&run,&json!({"mode":"replace","text":"Rebuilt from retained sources"})).unwrap();
        assert!(context(&db,&run).unwrap().is_null());
        assert_eq!(db.bot(&run.bot_id).unwrap().memory,"");
        let view=read(&db,&run,&json!({})).unwrap().to_string();
        assert!(view.contains("New verified completion") && view.contains("Rebuilt from retained sources"));
        assert!(!view.contains("claim"));
        // The replaced memory is hidden from the bot, never destroyed.
        assert!(!search(&db,&run,&json!({"query":"claim"})).unwrap().to_string().contains("claim from"));
        let kept:Vec<String>=db.0.lock().unwrap().prepare("SELECT body FROM memory_archive WHERE bot_id=? AND status='withdrawn' ORDER BY body").unwrap().query_map([&run.bot_id],|r|r.get(0)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert_eq!(kept,["Old claim from deleted messages","Quarantined core claim"]);
    }

    #[test]
    fn shared_rooms_cannot_read_private_memory_but_can_save_without_disclosure() {
        let (db,run)=fixture();
        remember(&db,&run,&json!({"text":"secret private preference"})).unwrap();
        let mut shared=run.clone();shared.chat_id="room".into();
        db.0.lock().unwrap().execute("UPDATE runs SET chat_id=? WHERE id=?",params![shared.chat_id,shared.id]).unwrap();
        assert!(read(&db,&shared,&json!({})).is_err());
        assert!(history(&db,&shared,&json!({})).is_err());
        assert!(crate::memory_notes::compress(&db,&shared,&json!({"summaries":[{"node":"0-1","text":"x"}]})).is_err());
        assert!(context(&db,&shared).unwrap().is_null());
        assert!(recall(&db,&shared).unwrap().is_null());
        let receipt=remember(&db,&shared,&json!({"mode":"append","text":"New public assignment"})).unwrap();
        assert_eq!(receipt["saved"],true);
        assert!(!receipt.to_string().contains("secret private preference"));
    }

    #[test]
    fn transfer_carries_notes_and_quarantine_without_reviving_withdrawn_memory() {
        for invalidated in [false,true] {
            let (db,run)=fixture();
            remember(&db,&run,&json!({"mode":"append","text":"Archived engagement detail"})).unwrap();
            if invalidated { db.0.lock().unwrap().execute("INSERT INTO continuity_memory_guard VALUES(?,1)",[&run.bot_id]).unwrap(); }
            db.finish(&run.id,"completed","","").unwrap();
            let package=db.prepare_transfer(&db::id(),"Fixture").unwrap();
            let destination=Db::open(":memory:").unwrap();
            destination.import_transfer(&package).unwrap();
            if invalidated {
                assert!(search(&destination,&run,&json!({"query":"engagement"})).is_err());
                remember(&destination,&run,&json!({"mode":"replace","text":"Rebuilt"})).unwrap();
                let view=read(&destination,&run,&json!({})).unwrap().to_string();
                assert!(view.contains("Rebuilt") && !view.contains("engagement"));
            } else {
                assert_eq!(search(&destination,&run,&json!({"query":"engagement"})).unwrap()["notes"]["items"].as_array().unwrap().len(),1);
            }
        }
    }

    #[test]
    fn deleting_a_bot_removes_its_private_memory_records() {
        let db=Db::open(":memory:").unwrap();
        let bot=crate::tests::bot(&db,"codex");
        legacy_core(&db,&bot.id,"Private preference");
        let c=db.0.lock().unwrap();
        c.execute("INSERT INTO memory_overflow(bot_id,source_run,body,status,created) VALUES(?,'','Private addition','pending',0)",[&bot.id]).unwrap();
        absorb(&c,&bot.id).unwrap();
        archive_insert(&c,&bot.id,"Private archived detail");
        c.execute("DELETE FROM bots WHERE id=?",[&bot.id]).unwrap();
        assert_eq!(c.query_row("SELECT count(*) FROM memory_archive_fts WHERE memory_archive_fts MATCH 'archived'",[],|r|r.get::<_,i64>(0)).unwrap(),0);
        for table in ["memory_versions","memory_overflow","memory_snapshots","memory_archive","memory_notes","memory_note_tree","memory_note_quarantine"] {
            assert_eq!(c.query_row(&format!("SELECT count(*) FROM {table}"),[],|r|r.get::<_,i64>(0)).unwrap(),0,"{table}");
        }
    }
}
