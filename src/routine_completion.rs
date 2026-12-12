//! Durable scheduled outcomes. A successful provider final can be a report;
//! quiet success requires an explicit receipt. Never infer an all-clear from prose.
use anyhow::{Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

pub const UNCLASSIFIED: &str = "This routine did not classify its result. Review task details and retry the check; no successful all-clear was recorded.";

const EMPTY_REPORT: &str = "The routine returned a placeholder instead of a result.";
fn placeholder(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("placeholder")
}

pub fn migrate(c: &Connection) -> Result<()> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS routine_execution(run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,root_run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE);
    CREATE TABLE IF NOT EXISTS routine_completion(run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,outcome TEXT NOT NULL CHECK(outcome IN ('quiet','report','error')),report TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS routine_publications(root_run_id TEXT PRIMARY KEY REFERENCES runs(id) ON DELETE CASCADE,run_id TEXT NOT NULL REFERENCES runs(id) ON DELETE CASCADE);")?;
    c.execute_batch(
        "CREATE INDEX IF NOT EXISTS routine_execution_root ON routine_execution(root_run_id);",
    )?;
    Ok(())
}
pub fn root(c: &Connection, run: &str) -> Result<Option<String>> {
    Ok(c.query_row(
        "SELECT root_run_id FROM routine_execution WHERE run_id=?",
        [run],
        |r| r.get(0),
    )
    .optional()?)
}
/// Provenance follows scheduled recoveries and command continuations. A
/// connector used in a normal conversation never makes it a monitor turn.
pub fn monitor_origin(c: &Connection, run: &str) -> Result<Option<&'static str>> {
    let mut stmt = c.prepare_cached(
        "WITH source(id) AS (SELECT COALESCE((SELECT root_run_id FROM routine_execution WHERE run_id=?1),?1))
         SELECT EXISTS(SELECT 1 FROM slack_runs WHERE run_id=source.id),
                EXISTS(SELECT 1 FROM mail_runs WHERE run_id=source.id AND kind='mail')
         FROM source",
    )?;
    Ok(stmt.query_row([run], |row| {
        Ok(if row.get::<_, bool>(0)? {
            Some("slack")
        } else if row.get::<_, bool>(1)? {
            Some("mail")
        } else {
            None
        })
    })?)
}

/// Only actual owner-facing messages or requests should reopen an archived DM.
pub fn reveal_monitor_chat(c: &Connection, run: &str) -> Result<()> {
    if monitor_origin(c, run)?.is_some() {
        c.execute(
            "UPDATE chats SET archived=0 WHERE archived=1
             AND id=(SELECT chat_id FROM runs WHERE id=? AND chat_id='dm-'||bot_id)",
            [run],
        )?;
    }
    Ok(())
}

/// Hide the recap of a delivered Slack reply. Leave the outcome, provider
/// events, approval receipts and recovery checks intact for the task history.
pub fn slack_recap(c: &Connection, run: &str) -> Result<bool> {
    if monitor_origin(c, run)? != Some("slack") || owner_alert(c, run)? {
        return Ok(false);
    }
    if !crate::slack_watch::replied(c, run)?
        && !crate::connector_artifacts::slack_message_sent(c, run)?
    {
        return Ok(false);
    }
    can_finish_quietly(c, run)
}

pub fn register(c: &Connection, run: &str, original: &str) -> Result<()> {
    ensure!(c.query_row("SELECT EXISTS(SELECT 1 FROM runs a JOIN runs b ON b.id=?2 JOIN routine_runs x ON x.run_id=a.id JOIN routine_runs y ON y.run_id=b.id WHERE a.id=?1 AND a.bot_id=b.bot_id AND a.chat_id=b.chat_id AND x.routine_id=y.routine_id)",params![run,original],|r|r.get::<_,bool>(0))?,"Scheduled execution identity changed");
    if let Some(old) = root(c, run)? {
        ensure!(old == original, "Scheduled execution root changed");
    } else {
        c.execute(
            "INSERT INTO routine_execution VALUES(?,?)",
            params![run, original],
        )?;
    }
    Ok(())
}
pub fn inherit(c: &Connection, source: &str, next: &str, original: &str) -> Result<()> {
    let original_routine: Option<String> = c
        .query_row(
            "SELECT routine_id FROM routine_runs WHERE run_id=?",
            [original],
            |r| r.get(0),
        )
        .optional()?;
    let source_routine: Option<String> = c
        .query_row(
            "SELECT routine_id FROM routine_runs WHERE run_id=?",
            [source],
            |r| r.get(0),
        )
        .optional()?;
    if original_routine.is_none() && source_routine.is_none() {
        return Ok(());
    }
    ensure!(
        original_routine.is_some()
            && (source_routine.is_none() || source_routine == original_routine),
        "Scheduled recovery membership changed"
    );
    ensure!(c.query_row("SELECT EXISTS(SELECT 1 FROM runs a JOIN runs b ON b.id=?2 JOIN runs n ON n.id=?3 WHERE a.id=?1 AND a.bot_id=b.bot_id AND a.chat_id=b.chat_id AND n.bot_id=b.bot_id AND n.chat_id=b.chat_id)",params![source,original,next],|r|r.get::<_,bool>(0))?,"Scheduled recovery ownership changed");
    if let Some(old) = root(c, source)? {
        ensure!(old == original, "Scheduled recovery root changed");
    }
    c.execute(
        "INSERT OR IGNORE INTO routine_runs(run_id,routine_id,quiet) VALUES(?,?,0)",
        params![next, original_routine],
    )?;
    register(c, original, original)?;
    register(c, next, original)?;
    Ok(())
}
pub fn current(c: &Connection, run: &str) -> Result<bool> {
    let Some(original) = root(c, run)? else {
        return Ok(true);
    };
    ensure!(c.query_row("SELECT EXISTS(SELECT 1 FROM runs a JOIN runs b ON b.id=?2 JOIN routine_runs x ON x.run_id=a.id JOIN routine_runs y ON y.run_id=b.id WHERE a.id=?1 AND a.bot_id=b.bot_id AND a.chat_id=b.chat_id AND x.routine_id=y.routine_id)",params![run,original],|r|r.get::<_,bool>(0))?,"Scheduled execution membership changed");
    let latest: String = c.query_row(
        "SELECT run_id FROM routine_execution WHERE root_run_id=? ORDER BY rowid DESC LIMIT 1",
        [original],
        |r| r.get(0),
    )?;
    Ok(latest == run
        && !c.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE run_id=? AND kind='task_continued')",
            [run],
            |r| r.get::<_, bool>(0),
        )?)
}
/// Shared quiet-completion guard: silence must not conceal files, failures or decisions.
pub fn ensure_quiet(c: &Connection, run: &str) -> Result<()> {
    ensure!(can_finish_quietly(c,run)?, "This task has an error, files or a pending decision; report it instead of finishing quietly");
    Ok(())
}
fn can_finish_quietly(c: &Connection, run: &str) -> Result<bool> {
    Ok(!crate::routine_recovery::blocks_quiet(c,run)? && !c.query_row("SELECT EXISTS(SELECT 1 FROM attachments WHERE run_id=?1) OR EXISTS(SELECT 1 FROM deliverables WHERE run_id=?1) OR EXISTS(SELECT 1 FROM approvals WHERE run_id=?1 AND status='pending') OR EXISTS(SELECT 1 FROM user_tasks WHERE run_id=?1 AND status IN ('pending','ready')) OR EXISTS(SELECT 1 FROM questions WHERE run_id=?1 AND status='pending')",[run],|r|r.get::<_,bool>(0))?)
}
fn note(args: &Value) -> Result<Option<&str>> {
    args.get("note").map(|v| {
        let text=v.as_str().ok_or_else(|| anyhow::anyhow!("The internal note must be text"))?.trim();
        ensure!(!text.is_empty() && text.len()<=1000 && !text.contains('\0'), "Keep the internal note between 1 and 1000 bytes, without secrets");
        Ok(text)
    }).transpose()
}
pub fn record_note(c: &Connection, run: &str, args: &Value) -> Result<()> {
    let Some(note)=note(args)? else { return Ok(()) };
    let previous: Option<String>=c.query_row("SELECT json_extract(body,'$.note') FROM events WHERE run_id=? AND kind='background_note' ORDER BY seq DESC LIMIT 1",[run],|r|r.get(0)).optional()?;
    if let Some(previous)=previous {
        ensure!(previous==note,"This task already recorded a different internal note");
    } else {
        c.execute("INSERT INTO events(run_id,kind,body,created) VALUES(?,'background_note',?,?)",params![run,json!({"note":note,"statement_kind":"model_summary","visibility":"internal"}).to_string(),crate::db::now()])?;
    }
    Ok(())
}

fn owner_alert(c: &Connection, run: &str) -> Result<bool> {
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM events WHERE run_id=? AND kind='slack_owner_alert')",
        [run], |r| r.get(0),
    )?)
}

pub fn complete(c: &Connection, run: &str, args: &Value) -> Result<Value> {
    ensure!(
        args.as_object()
            .is_some_and(|v| v.keys().all(|k| matches!(k.as_str(), "outcome" | "report" | "note" | "notify_owner"))),
        "Use outcome, report and an optional internal note for routine completion"
    );
    let internal_note = note(args)?;
    let outcome = args["outcome"].as_str().unwrap_or("");
    let alert = args["notify_owner"] == true;
    if let Some(flag) = args.get("notify_owner") {
        ensure!(flag.is_boolean() && (!alert || outcome == "report")
            && monitor_origin(c, run)? == Some("slack"),
            "notify_owner is reserved for a separate Kindred alert from a Slack monitor");
    }
    ensure!(internal_note.is_none() || outcome == "quiet", "Internal notes belong to quiet outcomes; reports already retain their result");
    ensure!(
        matches!(outcome, "quiet" | "report" | "error"),
        "Choose quiet, report or error for this routine"
    );
    let report = args
        .get("report")
        .map(|v| {
            v.as_str()
                .ok_or_else(|| anyhow::anyhow!("Routine report must be text"))
        })
        .transpose()?
        .unwrap_or("")
        .trim();
    ensure!(
        report.len() <= 16000
            && !report.contains('\0')
            && ((outcome == "quiet" && report.is_empty())
                || (outcome != "quiet" && !report.is_empty())),
        "A report or error needs nonempty text; quiet must have no report"
    );
    ensure!(!placeholder(report), "Give the actual result or error. If the check succeeded with nothing to report, choose quiet and omit report.");
    if root(c, run)?.is_none() {
        register(c, run, run)?;
    }
    ensure!(current(c, run)?, "This scheduled attempt was superseded");
    ensure!(
        c.query_row(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE id=? AND status IN ('queued','running'))",
            [run],
            |r| r.get::<_, bool>(0)
        )?,
        "This routine is no longer running"
    );
    if outcome == "quiet" {
        ensure_quiet(c,run)?;
    }
    let previous: Option<(String, String)> = c
        .query_row(
            "SELECT outcome,report FROM routine_completion WHERE run_id=?",
            [run],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some(ref previous) = previous {
        ensure!(
            previous == &(outcome.into(), report.into()) && owner_alert(c, run)? == alert,
            "Routine completion was already recorded differently"
        );
    }
    if outcome == "quiet" { record_note(c,run,args)?; }
    if previous.is_none() {
        if alert {
            c.execute("INSERT INTO events(run_id,kind,body,created) VALUES(?,'slack_owner_alert','{}',?)",
                params![run,crate::db::now()])?;
        }
        c.execute(
            "INSERT INTO routine_completion VALUES(?,?,?)",
            params![run, outcome, report],
        )?;
    }
    c.execute(
        "UPDATE routine_runs SET quiet=? WHERE run_id=?",
        params![outcome == "quiet", run],
    )?;
    Ok(
        json!({"routine_complete":true,"outcome":outcome,"text":"Routine outcome recorded. No further public reply is needed."}),
    )
}
// The provider's successful terminal response is itself an explicit report.
// Do not force a replay of completed work just to obtain a bookkeeping tool.
// Quiet success still requires its durable tool receipt, and real failures or
// unfinished actions cannot be laundered into success by nonempty prose.
fn terminal_report(c: &Connection, run: &str, output: &str) -> Result<bool> {
    if output.trim().is_empty()
        || placeholder(output)
        || crate::quiet_output::is_marker(output)
        || crate::routine_recovery::blocks_quiet(c, run)?
    {
        return Ok(false);
    }
    Ok(!c.query_row("SELECT EXISTS(SELECT 1 FROM approvals WHERE run_id=?1 AND status='pending') OR EXISTS(SELECT 1 FROM questions WHERE run_id=?1 AND status='pending') OR EXISTS(SELECT 1 FROM user_tasks WHERE run_id=?1 AND status IN ('pending','ready')) OR EXISTS(SELECT 1 FROM connector_artifacts WHERE run_id=?1 AND status IN ('preparing','pending','approved','ready','executing','interrupted')) OR EXISTS(SELECT 1 FROM events WHERE run_id=?1 AND kind='tool_result' AND (json_extract(body,'$.uncertain_effect')=1 OR json_extract(body,'$.timed_out')=1 OR json_extract(body,'$.stopped')=1)) OR EXISTS(SELECT 1 FROM events requested WHERE requested.run_id=?1 AND requested.kind='tool_requested' AND NOT EXISTS(SELECT 1 FROM events result WHERE result.run_id=requested.run_id AND result.seq>requested.seq AND result.kind='tool_result' AND json_extract(result.body,'$.call_id')=json_extract(requested.body,'$.call_id')))",[run],|r|r.get::<_,bool>(0))?)
}
// None preserves the real provider failure/yield/legacy policy. Provisional final
// prose remains in the private event record when an explicit report replaces it.
pub fn finalize(
    c: &Connection,
    run: &str,
    status: &str,
    output: &str,
    error: &str,
) -> Result<Option<(String, String, String)>> {
    if root(c, run)?.is_none() || status != "completed" || !error.is_empty() {
        return Ok(None);
    }
    if c.query_row("SELECT EXISTS(SELECT 1 FROM events WHERE run_id=? AND kind IN ('question_wait','process_wait'))",[run],|r|r.get::<_,bool>(0))? {return Ok(None);}
    let mut outcome: Option<(String, String)> = c
        .query_row(
            "SELECT outcome,report FROM routine_completion WHERE run_id=?",
            [run],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if outcome.is_none() && terminal_report(c, run, output)? {
        c.execute(
            "INSERT INTO routine_completion VALUES(?,'report',?)",
            params![run, output],
        )?;
        c.execute("UPDATE routine_runs SET quiet=0 WHERE run_id=?", [run])?;
        c.execute("INSERT INTO events(run_id,kind,body,created) VALUES(?,'routine_terminal_report','{}',?)", params![run,crate::db::now()])?;
        outcome = Some(("report".into(), output.into()));
    }
    if !output.is_empty() {
        c.execute(
            "INSERT INTO events(run_id,kind,body,created) VALUES(?,'routine_provider_final',?,?)",
            params![run, json!({"text":output}).to_string(), crate::db::now()],
        )?;
    }
    Ok(Some(match outcome {
        Some((_, report)) if placeholder(&report) => ("failed".into(), output.into(), EMPTY_REPORT.into()),
        Some((kind, report)) if kind == "report" => ("completed".into(), report, String::new()),
        Some((kind, report)) if kind == "error" => ("failed".into(), output.into(), report),
        Some((_kind, _)) => ("completed".into(), String::new(), String::new()),
        None if placeholder(output) || (output.trim().is_empty() && c.query_row(
            "SELECT EXISTS(SELECT 1 FROM events WHERE run_id=? AND kind='tool_requested' AND json_extract(body,'$.tool')='routine_complete' AND lower(trim(json_extract(body,'$.args.report')))='placeholder')",
            [run], |r| r.get::<_,bool>(0),
        )?) => ("failed".into(), output.into(), EMPTY_REPORT.into()),
        None => ("failed".into(), output.into(), UNCLASSIFIED.into()),
    }))
}
// Only suppress filler from a scheduled check. The failed run remains visible
// in routine details and participates in the existing consecutive-failure policy.
pub fn hide_placeholder(c: &Connection, run: &str, output: &str, error: &str) -> Result<bool> {
    if !(error == EMPTY_REPORT || placeholder(error) || (error.is_empty() && placeholder(output))) {
        return Ok(false);
    }
    Ok(root(c,run)?.is_some() && can_finish_quietly(c,run)?)
}

pub fn repair_placeholder_messages(c: &Connection) -> Result<()> {
    let mut q=c.prepare("SELECT m.seq,r.id,r.output,r.error FROM chat_messages m JOIN runs r ON r.id=m.run_id JOIN routine_execution x ON x.run_id=r.id WHERE m.suppressed=0 AND m.kind='result' AND lower(trim(m.body)) IN ('placeholder','failed: placeholder')")?;
    let rows=q.query_map([], |r| Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (seq,run,output,error) in rows {
        if hide_placeholder(c,&run,&output,&error)? {
            c.execute("UPDATE chat_messages SET suppressed=1 WHERE seq=?", [seq])?;
        }
    }
    Ok(())
}
pub fn publish(c: &Connection, run: &str, completed: bool) -> Result<bool> {
    let Some(original) = root(c, run)? else {
        return Ok(true);
    };
    if !current(c, run)? {
        return Ok(false);
    }
    if !completed {
        return Ok(true);
    }
    let report: bool = c.query_row(
        "SELECT EXISTS(SELECT 1 FROM routine_completion WHERE run_id=? AND outcome='report')",
        [run],
        |r| r.get(0),
    )?;
    if !report {
        return Ok(true);
    }
    c.execute(
        "INSERT OR IGNORE INTO routine_publications VALUES(?,?)",
        params![original, run],
    )?;
    let winner: String = c.query_row(
        "SELECT run_id FROM routine_publications WHERE root_run_id=?",
        [original],
        |r| r.get(0),
    )?;
    if winner != run {
        c.execute("UPDATE routine_runs SET quiet=1 WHERE run_id=?", [run])?;
    }
    Ok(winner == run)
}

// Repair only this exact bookkeeping failure. Keep the original event evidence,
// existing message sequence, timestamps and unread position. No provider call,
// external action, fresh notification or old report redelivery is scheduled.
pub fn repair_terminal_reports(c: &Connection) -> Result<()> {
    let tx = c.unchecked_transaction()?;
    let rows=tx.prepare("SELECT r.id,r.output FROM runs r JOIN routine_execution x ON x.run_id=r.id WHERE r.status='failed' AND r.error=? AND NOT EXISTS(SELECT 1 FROM routine_completion WHERE run_id=r.id) AND NOT EXISTS(SELECT 1 FROM routine_publications p WHERE p.root_run_id=x.root_run_id AND p.run_id!=r.id) AND NOT EXISTS(SELECT 1 FROM approvals WHERE run_id=r.id AND status!='approved') AND NOT EXISTS(SELECT 1 FROM user_tasks WHERE run_id=r.id AND status NOT IN ('completed','resumed')) AND EXISTS(SELECT 1 FROM events e WHERE e.run_id=r.id AND e.kind='routine_provider_final' AND json_extract(e.body,'$.text')=r.output)")?
        .query_map([UNCLASSIFIED],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
    for (run, output) in rows {
        if !current(&tx, &run)? || !terminal_report(&tx, &run, &output)? {
            continue;
        }
        tx.execute(
            "INSERT INTO routine_completion VALUES(?,'report',?)",
            params![run, output],
        )?;
        tx.execute("UPDATE routine_runs SET quiet=0 WHERE run_id=?", [&run])?;
        ensure!(
            publish(&tx, &run, true)?,
            "Routine repair publication changed"
        );
        tx.execute(
            "UPDATE runs SET status='completed',error='' WHERE id=?",
            [&run],
        )?;
        // Record the verified projection repair before changing its display.
        // Continuity must distinguish this from editing the original evidence.
        tx.execute("INSERT INTO events(run_id,kind,body,created) VALUES(?,'routine_terminal_report_repaired',?,?)",params![run,json!({"previous_status":"failed","previous_error":UNCLASSIFIED}).to_string(),crate::db::now()])?;
        tx.execute(
            "UPDATE chat_messages SET body=? WHERE run_id=? AND kind='result'",
            params![output, run],
        )?;
    }
    tx.commit()?;
    Ok(())
}
