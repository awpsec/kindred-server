//! Memory notes, after OptMem (github.com/VictorTaelin/OptMem): an append-only
//! log of one-line memories per bot, plus a binary tree of one-line summaries
//! over aligned power-of-two ranges. Each owner-DM turn sees a bounded view:
//! recent notes verbatim and older ranges as summaries, so detail decays with
//! age while the token cost stays fixed. The log itself is never rewritten and
//! stays searchable word for word. Summaries are written by the bot itself
//! when a range is needed; there is no background inference.
use crate::db::{self, Db, Run};
use anyhow::{Result, anyhow, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

/// The longest single note, in UTF-8 bytes (OptMem's default).
pub const NOTE_BYTES: usize = 280;
/// The most lines the immediate memory view shows.
const VIEW_LINES: usize = 192;
/// Token budget of the immediate memory view.
pub const VIEW_TOKENS: usize = 16_000;
/// Ranges up to this many notes are summarized from the raw notes.
const RAW_MAX: i64 = 16;
const SEARCH_LIMIT: i64 = 20;
/// Placeholder kept in the log when the owner deletes a note, so positions hold.
const REMOVED: &str = "[removed by owner]";

pub fn migrate(c: &Connection) -> Result<()> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS memory_notes(bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
        idx INTEGER NOT NULL,created INTEGER NOT NULL,body TEXT NOT NULL,source_run TEXT NOT NULL DEFAULT '',PRIMARY KEY(bot_id,idx));
      CREATE TABLE IF NOT EXISTS memory_note_tree(bot_id TEXT NOT NULL REFERENCES bots(id) ON DELETE CASCADE,
        lo INTEGER NOT NULL,hi INTEGER NOT NULL,body TEXT NOT NULL,created INTEGER NOT NULL,PRIMARY KEY(bot_id,lo,hi));
      CREATE TRIGGER IF NOT EXISTS memory_notes_cleared AFTER UPDATE OF memory ON bots WHEN old.memory<>new.memory AND trim(new.memory)='' BEGIN
        DELETE FROM memory_note_tree WHERE bot_id=new.id;
        DELETE FROM memory_notes WHERE bot_id=new.id;
      END;")?;
    Ok(())
}

fn total(c: &Connection, bot: &str) -> Result<i64> {
    Ok(c.query_row("SELECT COALESCE(max(idx)+1,0) FROM memory_notes WHERE bot_id=?", [bot], |r| r.get(0))?)
}

/// Split text into notes: one per line, long lines broken at word boundaries.
pub fn split(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let mut cur = String::new();
        for word in line.split_whitespace() {
            let mut word = word;
            while word.len() > NOTE_BYTES {
                if !cur.is_empty() { out.push(std::mem::take(&mut cur)); }
                let mut cut = NOTE_BYTES;
                while !word.is_char_boundary(cut) { cut -= 1; }
                out.push(word[..cut].to_owned());
                word = &word[cut..];
            }
            if !cur.is_empty() && cur.len() + 1 + word.len() > NOTE_BYTES { out.push(std::mem::take(&mut cur)); }
            if !cur.is_empty() { cur.push(' '); }
            cur.push_str(word);
        }
        if !cur.is_empty() { out.push(cur); }
    }
    out
}

/// Append notes. Exact repeats of an existing note are skipped. Returns the
/// indices of the notes written.
pub fn save(c: &Connection, bot: &str, run: &str, text: &str) -> Result<Vec<i64>> {
    let notes = split(text);
    ensure!(!notes.is_empty(), "Memory addition must not be empty");
    ensure!(notes.len() <= 64, "Save at most 64 notes at once; keep each to one lasting fact");
    let mut next = total(c, bot)?;
    let mut ids = Vec::new();
    for note in notes {
        let known: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM memory_notes WHERE bot_id=? AND body=?)", params![bot, note], |r| r.get(0))?;
        if known { continue; }
        c.execute("INSERT INTO memory_notes(bot_id,idx,created,body,source_run) VALUES(?,?,?,?,?)", params![bot, next, db::now(), note, run])?;
        ids.push(next);
        next += 1;
    }
    Ok(ids)
}

fn tile(t: i64, alpha: f64) -> Vec<(i64, i64)> {
    let mut root = 1;
    while root < t { root *= 2; }
    let (mut out, mut stack) = (Vec::new(), vec![(0, root)]);
    while let Some((lo, hi)) = stack.pop() {
        if lo >= t { continue; }
        let size = hi - lo;
        if size > 1 && (hi > t || size as f64 > alpha * (t - lo) as f64) {
            let mid = (lo + hi) / 2;
            stack.push((mid, hi));
            stack.push((lo, mid));
        } else {
            out.push((lo, hi));
        }
    }
    out.sort();
    out
}

/// At most `budget` aligned ranges tiling [0,t): single notes near the present,
/// larger ranges further back. If everything fits, every note is shown.
pub fn cover(t: i64, budget: usize) -> Vec<(i64, i64)> {
    if t <= 0 { return vec![]; }
    if t as usize <= budget { return (0..t).map(|i| (i, i + 1)).collect(); }
    let (mut lo, mut hi) = (0.0, 1.0);
    for _ in 0..60 {
        let mid = (lo + hi) / 2.0;
        if tile(t, mid).len() > budget { lo = mid; } else { hi = mid; }
    }
    let mut out = tile(t, hi);
    // Spend any spare lines on the newest coarse range.
    while out.len() < budget {
        let Some(i) = out.iter().rposition(|b| b.1 - b.0 > 1) else { break };
        let (a, b) = out[i];
        let mid = (a + b) / 2;
        out.splice(i..=i, [(a, mid), (mid, b)]);
    }
    out
}

fn summary(c: &Connection, bot: &str, lo: i64, hi: i64) -> Result<Option<String>> {
    Ok(c.query_row("SELECT body FROM memory_note_tree WHERE bot_id=? AND lo=? AND hi=?", params![bot, lo, hi], |r| r.get(0)).optional()?)
}
fn notes(c: &Connection, bot: &str, lo: i64, hi: i64) -> Result<Vec<String>> {
    Ok(c.prepare("SELECT idx,created,body FROM memory_notes WHERE bot_id=? AND idx>=? AND idx<? ORDER BY idx")?
        .query_map(params![bot, lo, hi], |r| Ok(line(r.get(0)?, r.get(1)?, &r.get::<_, String>(2)?)))?
        .collect::<rusqlite::Result<_>>()?)
}
fn line(idx: i64, created: i64, body: &str) -> String {
    let date = chrono::DateTime::from_timestamp(created, 0).map(|d| d.format("%Y-%m-%d").to_string()).unwrap_or_default();
    format!("#{idx} {date} {body}")
}
fn label(lo: i64, hi: i64) -> String { format!("{lo}-{}", hi - 1) }

/// Missing summaries the view needs, each preceded by the halves it is built
/// from. Smallest first, so every listed range can be written in order.
fn due(c: &Connection, bot: &str, t: i64) -> Result<Vec<(i64, i64)>> {
    fn need(c: &Connection, bot: &str, lo: i64, hi: i64, out: &mut Vec<(i64, i64)>) -> Result<()> {
        if hi - lo < 2 || out.contains(&(lo, hi)) || summary(c, bot, lo, hi)?.is_some() { return Ok(()); }
        if hi - lo > RAW_MAX {
            let mid = (lo + hi) / 2;
            need(c, bot, lo, mid, out)?;
            need(c, bot, mid, hi, out)?;
        }
        out.push((lo, hi));
        Ok(())
    }
    let mut out = Vec::new();
    for (lo, hi) in cover(t, VIEW_LINES) { need(c, bot, lo, hi, &mut out)?; }
    out.sort_by_key(|(lo, hi)| (hi - lo, *lo));
    Ok(out)
}

/// The material for one summary: raw notes for small ranges, else the two
/// half summaries.
fn sources(c: &Connection, bot: &str, lo: i64, hi: i64) -> Result<Option<Vec<String>>> {
    if hi - lo <= RAW_MAX { return Ok(Some(notes(c, bot, lo, hi)?)); }
    let mid = (lo + hi) / 2;
    let mut out = Vec::new();
    for (a, b) in [(lo, mid), (mid, hi)] {
        let Some(s) = summary(c, bot, a, b)? else { return Ok(None) };
        out.push(format!("#{} {s}", label(a, b)));
    }
    Ok(Some(out))
}

fn compression(c: &Connection, bot: &str, t: i64) -> Result<Value> {
    let todo = due(c, bot, t)?;
    let Some(&(lo, hi)) = todo.first() else { return Ok(Value::Null) };
    Ok(json!({"node":label(lo,hi),"remaining":todo.len()-1,"from":sources(c,bot,lo,hi)?.unwrap_or_default(),
        "instructions":format!("Summarize these into one line of at most {NOTE_BYTES} bytes: keep what has lasting effect, invent nothing. Save with memory_compact(node,text) before your next action.")}))
}

/// Render one range, descending into its halves while its summary is missing.
fn render(c: &Connection, bot: &str, lo: i64, hi: i64, out: &mut Vec<String>) -> Result<()> {
    if hi - lo == 1 { out.extend(notes(c, bot, lo, hi)?); return Ok(()); }
    if let Some(s) = summary(c, bot, lo, hi)? { out.push(format!("#{} {s}", label(lo, hi))); return Ok(()); }
    let mid = (lo + hi) / 2;
    render(c, bot, lo, mid, out)?;
    render(c, bot, mid, hi, out)
}

/// The immediate memory view: newest first, at most VIEW_TOKENS.
pub fn view(c: &Connection, bot: &str) -> Result<Value> {
    let t = total(c, bot)?;
    if t == 0 { return Ok(Value::Null); }
    let mut lines = Vec::new();
    for (lo, hi) in cover(t, VIEW_LINES) { render(c, bot, lo, hi, &mut lines)?; }
    lines.reverse();
    let mut used = 0;
    let mut kept = Vec::new();
    for l in lines.iter() {
        let cost = crate::continuity::store::estimated_tokens(l) + 2;
        if used + cost > VIEW_TOKENS { break; }
        used += cost;
        kept.push(l.clone());
    }
    let omitted = lines.len() - kept.len();
    let mut out = json!({"total":t,"items":kept,"compress":compression(c,bot,t)?,
        "instructions":"Your notes, newest first. #a-b lines summarize older ranges: memory_search(#a-b) opens one; other queries find notes word for word. Save new lasting facts with remember(scope=archive). When compress is set, do it first."});
    if omitted > 0 { out["older_omitted"] = json!(omitted); }
    Ok(out)
}

fn private_view(c: &Connection, run: &Run) -> Result<()> {
    crate::memory_maintenance::private_valid(c, run)
}

/// Owner-DM context entry. Shared rooms and quarantined memory get nothing.
pub fn context(db: &Db, run: &Run) -> Result<Value> {
    let c = db.0.lock().unwrap();
    if private_view(&c, run).is_err() { return Ok(Value::Null); }
    view(&c, &run.bot_id)
}

/// The next due summary after a save, shown only where notes may be read.
pub fn next(c: &Connection, run: &Run) -> Result<Value> {
    if private_view(c, run).is_err() { return Ok(Value::Null); }
    compression(c, &run.bot_id, total(c, &run.bot_id)?)
}

fn node(s: &str) -> Result<(i64, i64)> {
    let bad = || anyhow!("'{s}' is not a range. Copy one like 16-31 from your notes");
    let (a, b) = s.trim().trim_start_matches('#').split_once('-').ok_or_else(bad)?;
    let (lo, hi): (i64, i64) = (a.parse().map_err(|_| bad())?, b.parse::<i64>().map_err(|_| bad())? + 1);
    let n = hi - lo;
    ensure!(lo >= 0 && n >= 2 && n & (n - 1) == 0 && lo % n == 0, "{s} is not a range. Copy one like 16-31 from your notes");
    Ok((lo, hi))
}

/// Write (or rewrite) one summary. A rewrite drops every summary built on it;
/// they come due again. The notes themselves never change.
pub fn compress(db: &Db, run: &Run, args: &Value) -> Result<Value> {
    let (lo, hi) = node(args["node"].as_str().unwrap_or(""))?;
    let text = args["text"].as_str().map(str::trim).unwrap_or("");
    ensure!(!text.is_empty() && !text.contains(['\n', '\r']), "A summary is one non-empty line");
    ensure!(text.len() <= NOTE_BYTES, "Too long: {} bytes, limit {NOTE_BYTES}. Compress it further", text.len());
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction()?;
    private_view(&tx, run)?;
    let t = total(&tx, &run.bot_id)?;
    ensure!(hi <= t, "Range {} is beyond your {t} notes", label(lo, hi));
    ensure!(sources(&tx, &run.bot_id, lo, hi)?.is_some(), "Summarize both halves of {} first", label(lo, hi));
    tx.execute("DELETE FROM memory_note_tree WHERE bot_id=? AND lo<=? AND hi>=?", params![run.bot_id, lo, hi])?;
    tx.execute("INSERT INTO memory_note_tree VALUES(?,?,?,?,?)", params![run.bot_id, lo, hi, text, db::now()])?;
    let next = compression(&tx, &run.bot_id, t)?;
    tx.commit()?;
    Ok(json!({"saved":true,"node":label(lo,hi),"compress":next}))
}

/// Open a range into its two halves, down to the raw notes.
pub fn zoom(db: &Db, run: &Run, args: &Value) -> Result<Value> {
    let (lo, hi) = node(args["node"].as_str().unwrap_or(""))?;
    let c = db.0.lock().unwrap();
    private_view(&c, run)?;
    ensure!(hi <= total(&c, &run.bot_id)?, "Range {} is beyond your notes", label(lo, hi));
    let mid = (lo + hi) / 2;
    let mut halves = Vec::new();
    for (a, b) in [(lo, mid), (mid, hi)] {
        let mut lines = Vec::new();
        match summary(&c, &run.bot_id, a, b)? {
            Some(s) if b - a > 1 => lines.push(format!("#{} {s}", label(a, b))),
            _ if b - a <= RAW_MAX => lines = notes(&c, &run.bot_id, a, b)?,
            _ => render(&c, &run.bot_id, a, b, &mut lines)?,
        }
        halves.push(json!({"node":if b-a>1 {label(a,b)} else {a.to_string()},"lines":lines}));
    }
    Ok(json!({"node":label(lo,hi),"halves":halves}))
}

fn matches(c: &Connection, bot: &str, query: &str, limit: i64, offset: i64) -> Result<Vec<String>> {
    let terms: Vec<String> = query.split_whitespace().map(|t| t.trim_matches('"').to_lowercase()).filter(|t| !t.is_empty()).take(8).collect();
    let mut sql = "SELECT idx,created,body FROM memory_notes WHERE bot_id=?".to_owned();
    for _ in &terms { sql.push_str(" AND instr(lower(body),?)>0"); }
    sql.push_str(" ORDER BY idx DESC LIMIT ? OFFSET ?");
    let mut values: Vec<rusqlite::types::Value> = vec![bot.to_owned().into()];
    values.extend(terms.into_iter().map(Into::into));
    values.push(limit.into());
    values.push(offset.into());
    Ok(c.prepare(&sql)?.query_map(rusqlite::params_from_iter(values), |r| Ok(line(r.get(0)?, r.get(1)?, &r.get::<_, String>(2)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Word-for-word search over every note (all words must appear, any case).
/// An empty query lists the newest.
pub fn search(c: &Connection, run: &Run, query: &str, offset: i64) -> Result<Value> {
    private_view(c, run)?;
    let found = matches(c, &run.bot_id, query, SEARCH_LIMIT, offset)?;
    let more = found.len() as i64 == SEARCH_LIMIT;
    Ok(json!({"items":found,"total":total(c,&run.bot_id)?,"next_offset":if more {Some(offset+SEARCH_LIMIT)} else {None}}))
}

/// Owner listing for the memory editor, newest first.
pub fn owner_list(c: &Connection, bot: &str, query: &str, limit: i64, offset: i64) -> Result<Vec<Value>> {
    let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).take(8).collect();
    let mut sql = "SELECT idx,created,body FROM memory_notes WHERE bot_id=? AND body<>?".to_owned();
    for _ in &terms { sql.push_str(" AND instr(lower(body),?)>0"); }
    sql.push_str(" ORDER BY idx DESC LIMIT ? OFFSET ?");
    let mut values: Vec<rusqlite::types::Value> = vec![bot.to_owned().into(), REMOVED.to_owned().into()];
    values.extend(terms.into_iter().map(Into::into));
    values.push(limit.into());
    values.push(offset.into());
    Ok(c.prepare(&sql)?.query_map(rusqlite::params_from_iter(values), |r| Ok(json!({"id":-(r.get::<_,i64>(0)?+1),"created":r.get::<_,i64>(1)?,"origin":"note","text":r.get::<_,String>(2)?})))?
        .collect::<rusqlite::Result<_>>()?)
}
pub fn owner_count(c: &Connection, bot: &str, query: &str) -> Result<i64> {
    Ok(owner_list(c, bot, query, i64::MAX, 0)?.len() as i64)
}

/// The owner can remove a note. Its position stays (the tree is positional);
/// every summary covering it is dropped and rebuilt without it.
pub fn owner_remove(c: &Connection, bot: &str, idx: i64) -> Result<()> {
    let tx = c.unchecked_transaction()?;
    ensure!(tx.execute("UPDATE memory_notes SET body=? WHERE bot_id=? AND idx=? AND body<>?", params![REMOVED, bot, idx, REMOVED])? == 1, "Memory note not found");
    tx.execute("DELETE FROM memory_note_tree WHERE bot_id=? AND lo<=? AND hi>?", params![bot, idx, idx])?;
    tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (Db, Run) {
        let db = Db::open(":memory:").unwrap();
        let bot = crate::tests::bot(&db, "codex");
        db.queue(&bot.id, "Remember things", 0).unwrap();
        let run = db.claim_bot(&bot.id).unwrap().unwrap();
        (db, run)
    }
    fn add(db: &Db, run: &Run, n: i64) {
        let c = db.0.lock().unwrap();
        for i in 0..n { save(&c, &run.bot_id, &run.id, &format!("Fact number {i} about the Pioneer account.")).unwrap(); }
    }

    #[test]
    fn cover_keeps_recent_notes_verbatim_and_tiles_everything_within_budget() {
        assert_eq!(cover(5, 192), (0..5).map(|i| (i, i + 1)).collect::<Vec<_>>());
        for t in [193, 500, 4096, 100_000] {
            let blocks = cover(t, 192);
            assert!(blocks.len() <= 192 && blocks.len() > 150, "{t}: {}", blocks.len());
            assert_eq!(blocks[0].0, 0);
            assert_eq!(blocks.last().unwrap().1, t);
            assert!(blocks.windows(2).all(|w| w[0].1 == w[1].0));
            assert!(blocks.iter().all(|(lo, hi)| { let n = hi - lo; n & (n - 1) == 0 && lo % n == 0 }));
            assert_eq!(blocks.last().unwrap().1 - blocks.last().unwrap().0, 1);
        }
    }

    #[test]
    fn long_text_splits_into_one_line_notes_without_losing_words() {
        let text = format!("First fact.\n\n{}\n{}", "word ".repeat(120), "x".repeat(700));
        let notes = split(&text);
        assert!(notes.iter().all(|n| n.len() <= NOTE_BYTES && !n.contains('\n')));
        assert_eq!(notes[0], "First fact.");
        assert_eq!(notes.join(" ").split_whitespace().filter(|w| *w == "word").count(), 120);
        assert_eq!(notes.iter().filter(|n| n.starts_with('x')).map(|n| n.len()).sum::<usize>(), 700);
        assert_eq!(split("é".repeat(200).as_str()).iter().map(|n| n.chars().count()).sum::<usize>(), 200);
    }

    #[test]
    fn view_stays_within_sixteen_thousand_tokens_and_asks_for_summaries_only_when_needed() {
        let (db, run) = fixture();
        add(&db, &run, 150);
        let v = context(&db, &run).unwrap();
        assert_eq!(v["items"].as_array().unwrap().len(), 150);
        assert!(v["compress"].is_null());
        assert!(v["items"][0].as_str().unwrap().contains("Fact number 149"));
        // Repeats are not saved twice.
        assert!(save(&db.0.lock().unwrap(), &run.bot_id, &run.id, "Fact number 3 about the Pioneer account.").unwrap().is_empty());
        let long = "Detail ".repeat(38);
        { let c = db.0.lock().unwrap(); for i in 0..400 { save(&c, &run.bot_id, &run.id, &format!("{i} {long}")).unwrap(); } }
        let v = context(&db, &run).unwrap();
        let shown: usize = v["items"].as_array().unwrap().iter().map(|l| crate::continuity::store::estimated_tokens(l.as_str().unwrap()) + 2).sum();
        assert!(shown <= VIEW_TOKENS, "{shown}");
        assert!(v["older_omitted"].as_u64().unwrap() > 0);
        let due = &v["compress"];
        let (lo, hi) = node(due["node"].as_str().unwrap()).unwrap();
        assert_eq!(hi - lo, 2);
        assert_eq!(due["from"].as_array().unwrap().len(), 2);
        // Summaries replace raw lines; the cover never repeats a note.
        let mut steps = 0;
        let mut next = due.clone();
        while let Some(n) = next["node"].as_str() {
            next = compress(&db, &run, &json!({"node":n,"text":format!("Summary of {n}")})).unwrap()["compress"].clone();
            steps += 1;
            assert!(steps < 600);
        }
        let v = context(&db, &run).unwrap();
        assert!(v["compress"].is_null());
        assert!(v.get("older_omitted").is_none());
        let items = v["items"].as_array().unwrap();
        assert!(items.len() <= VIEW_LINES);
        assert!(items.last().unwrap().as_str().unwrap().starts_with("#0-"));
        assert!(items[0].as_str().unwrap().contains("399 Detail"));
    }

    #[test]
    fn summaries_validate_and_rewrites_drop_what_was_built_on_them() {
        let (db, run) = fixture();
        add(&db, &run, 64);
        assert!(compress(&db, &run, &json!({"node":"1-2","text":"x"})).is_err());
        assert!(compress(&db, &run, &json!({"node":"0-31","text":"x"})).is_err(), "halves first");
        assert!(compress(&db, &run, &json!({"node":"0-127","text":"x"})).is_err());
        assert!(compress(&db, &run, &json!({"node":"0-1","text":"two\nlines"})).is_err());
        assert!(compress(&db, &run, &json!({"node":"0-1","text":"y".repeat(281)})).is_err());
        for n in ["0-15", "16-31"] { compress(&db, &run, &json!({"node":n,"text":format!("S {n}")})).unwrap(); }
        compress(&db, &run, &json!({"node":"0-31","text":"Big"})).unwrap();
        assert_eq!(zoom(&db, &run, &json!({"node":"0-31"})).unwrap()["halves"][1]["lines"][0], "#16-31 S 16-31");
        assert_eq!(zoom(&db, &run, &json!({"node":"32-63"})).unwrap()["halves"][0]["lines"].as_array().unwrap().len(), 16);
        assert_eq!(crate::memory_maintenance::search(&db, &run, &json!({"query":"#0-31"})).unwrap()["node"], "0-31");
        compress(&db, &run, &json!({"node":"16-31","text":"Fixed"})).unwrap();
        assert!(summary(&db.0.lock().unwrap(), &run.bot_id, 0, 32).unwrap().is_none());
        assert_eq!(summary(&db.0.lock().unwrap(), &run.bot_id, 0, 16).unwrap().unwrap(), "S 0-15");
    }

    #[test]
    fn notes_are_private_to_the_owner_dm_searchable_and_withdrawn_by_clear() {
        let (db, run) = fixture();
        add(&db, &run, 30);
        let c = db.0.lock().unwrap();
        let hits = search(&c, &run, "FACT number 21", 0).unwrap();
        assert_eq!(hits["items"].as_array().unwrap().len(), 1);
        assert!(hits["items"][0].as_str().unwrap().contains("number 21 about"));
        assert_eq!(search(&c, &run, "", 0).unwrap()["next_offset"], 20);
        let mut shared = run.clone();
        shared.chat_id = "room".into();
        c.execute("UPDATE runs SET chat_id=? WHERE id=?", params![shared.chat_id, shared.id]).unwrap();
        assert!(search(&c, &shared, "pioneer", 0).is_err());
        assert!(next(&c, &shared).unwrap().is_null());
        drop(c);
        assert!(context(&db, &shared).unwrap().is_null());
        // Owner removal keeps positions and drops covering summaries.
        db.0.lock().unwrap().execute("UPDATE runs SET chat_id=? WHERE id=?", params![run.chat_id, run.id]).unwrap();
        compress(&db, &run, &json!({"node":"0-1","text":"Pair"})).unwrap();
        let c = db.0.lock().unwrap();
        owner_remove(&c, &run.bot_id, 1).unwrap();
        assert!(owner_remove(&c, &run.bot_id, 1).is_err());
        assert!(summary(&c, &run.bot_id, 0, 2).unwrap().is_none());
        assert_eq!(total(&c, &run.bot_id).unwrap(), 30);
        assert_eq!(owner_count(&c, &run.bot_id, "").unwrap(), 29);
        c.execute("INSERT INTO continuity_memory_guard VALUES(?,1)", [&run.bot_id]).unwrap();
        drop(c);
        assert!(context(&db, &run).unwrap().is_null());
        db.0.lock().unwrap().execute("DELETE FROM continuity_memory_guard", []).unwrap();
        db.save_bot_text(&run.bot_id, "memory", "Core", None).unwrap();
        db.save_bot_text(&run.bot_id, "memory", "", None).unwrap();
        assert_eq!(total(&db.0.lock().unwrap(), &run.bot_id).unwrap(), 0);
    }
}
