//! Secure entry for passwords, one-time codes and API keys.
//!
//! The person types values into a chat card. Values live only in this
//! process's memory, bound to the requesting run and bot, and expire with the
//! task. The database, chat rows, events, approvals and the model only ever
//! see opaque `secret:` references; tool output is scrubbed of the values
//! before anything records or returns it.
use crate::{
    db::{self, Db, Run},
    runtime::App,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};

pub const PREFIX: &str = "secret:";
const HOLD: Duration = Duration::from_secs(30 * 60);
const WAIT: Duration = Duration::from_secs(30 * 60);
const KINDS: [&str; 5] = ["password", "code", "api_key", "token", "text"];
pub const HIDDEN: &str = "[secret hidden]";

struct Held {
    run_id: String,
    bot_id: String,
    label: String,
    value: String,
    expires: Instant,
}
impl Drop for Held {
    fn drop(&mut self) {
        // Best-effort wipe of the heap copy this store owns.
        let mut bytes = std::mem::take(&mut self.value).into_bytes();
        for b in bytes.iter_mut() {
            unsafe { std::ptr::write_volatile(b, 0) };
        }
    }
}
#[derive(Default)]
struct Store {
    held: HashMap<String, Held>,
    // Submitted answers waiting for the requesting tool call to collect them.
    answers: HashMap<String, Value>,
}
// Process-wide: references are random and always checked against run and bot,
// so profiles sharing a process cannot resolve each other's values.
static STORE: LazyLock<Mutex<Store>> = LazyLock::new(Default::default);

fn sweep(store: &mut Store) {
    let now = Instant::now();
    store.held.retain(|_, h| h.expires > now);
}

pub fn migrate(c: &rusqlite::Connection) -> Result<()> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS secret_requests(id TEXT PRIMARY KEY,run_id TEXT NOT NULL,chat_id TEXT NOT NULL,bot_id TEXT NOT NULL,body TEXT NOT NULL,status TEXT NOT NULL,created INTEGER NOT NULL,resolved INTEGER NOT NULL DEFAULT 0);
        UPDATE secret_requests SET status='expired',resolved=strftime('%s','now') WHERE status='pending';")?;
    Ok(())
}

fn clean(text: &str, limit: usize, what: &str) -> Result<String> {
    let text = text.trim();
    ensure!(text.chars().count() <= limit && !text.chars().any(char::is_control), "{what} must be one line of at most {limit} characters");
    Ok(text.into())
}

/// Validates the bot's request; never contains values.
pub fn validate(args: &Value) -> Result<Value> {
    let title = clean(args["title"].as_str().unwrap_or(""), 120, "title")?;
    ensure!(!title.is_empty(), "Give the card a short title, such as Sign in to GitHub");
    let reason = args["reason"].as_str().unwrap_or("").trim();
    ensure!(reason.len() <= 600, "Keep reason under 600 characters");
    let service = clean(args["service"].as_str().unwrap_or(""), 120, "service")?;
    let url = args["url"].as_str().unwrap_or("").trim();
    ensure!(url.is_empty() || (url.starts_with("https://") && url.len() <= 2000 && !url.chars().any(|c| c.is_whitespace() || c.is_control())), "url must be an https:// link");
    let fields = args["fields"].as_array().context("fields must list 1 to 4 values to enter")?;
    ensure!((1..=4).contains(&fields.len()), "fields must list 1 to 4 values to enter");
    let mut out = Vec::new();
    let mut names = std::collections::HashSet::new();
    for f in fields {
        let name = f["name"].as_str().unwrap_or("");
        ensure!(!name.is_empty() && name.len() <= 32 && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'), "Field names use 1-32 lowercase letters, digits or _");
        ensure!(names.insert(name.to_owned()), "Field names must be unique");
        let label = clean(f["label"].as_str().unwrap_or(""), 80, "label")?;
        ensure!(!label.is_empty(), "Label every field");
        let kind = f["kind"].as_str().unwrap_or("password");
        ensure!(KINDS.contains(&kind), "Field kind must be one of password, code, api_key, token or text");
        out.push(json!({"name":name,"label":label,"kind":kind}));
    }
    ensure!(out.iter().any(|f| f["kind"] != "text"), "Use request_secret for at least one secret value; ask ordinary questions in chat");
    Ok(json!({"title":title,"reason":reason,"service":service,"url":url,"fields":out}))
}

pub fn record(c: &rusqlite::Connection, id: &str) -> Result<Value> {
    let (run, chat, bot, body, status, created, resolved): (String, String, String, String, String, i64, i64) = c.query_row(
        "SELECT run_id,chat_id,bot_id,body,status,created,resolved FROM secret_requests WHERE id=?", [id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?)))?;
    let mut v: Value = serde_json::from_str(&body)?;
    for (k, x) in [("id", json!(id)), ("run_id", json!(run)), ("chat_id", json!(chat)), ("bot_id", json!(bot)), ("status", json!(status)), ("created", json!(created)), ("resolved", json!(resolved))] {
        v[k] = x;
    }
    Ok(v)
}

pub(crate) fn finish(db: &Db, id: &str, from: &str, to: &str) -> Result<bool> {
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction()?;
    let run: Option<String> = tx.query_row("SELECT run_id FROM secret_requests WHERE id=? AND status=?", params![id, from], |r| r.get(0)).optional()?;
    let Some(run) = run else { return Ok(false) };
    tx.execute("UPDATE secret_requests SET status=?,resolved=? WHERE id=?", params![to, db::now(), id])?;
    tx.execute("UPDATE runs SET status='running' WHERE id=? AND status='awaiting_user'", [&run])?;
    tx.execute("INSERT INTO events(run_id,kind,body,created) VALUES(?,'secret_request_resolved',?,?)", params![run, json!({"id":id,"status":to}).to_string(), db::now()])?;
    tx.commit()?;
    Ok(true)
}

// Reuse the same pending-card lifecycle for owner-only browser and phone
// actions. Only display metadata belongs in these rows.
pub(crate) fn begin(app: &App, run: &Run, id: &str, body: &Value) -> Result<()> {
    let destination = format!("dm-{}", run.bot_id);
    {
        let mut c = app.db.0.lock().unwrap();
        let tx = c.transaction()?;
        ensure!(!tx.query_row("SELECT EXISTS(SELECT 1 FROM secret_requests WHERE run_id=? AND status='pending')", [&run.id], |r| r.get::<_, bool>(0))?, "A secure entry card is already waiting in this task");
        if body["interaction"]=="device_link" {
            ensure!(!tx.query_row("SELECT EXISTS(SELECT 1 FROM secret_requests WHERE (status='pending' OR run_id=?) AND json_extract(body,'$.interaction')='device_link')", [&run.id], |r|r.get::<_,bool>(0))?, "This VM already has a pending sign-in or this task's sign-in has ended. Do not repeat it.");
        }
        ensure!(tx.execute("UPDATE runs SET status='awaiting_user' WHERE id=? AND bot_id=? AND status='running'", params![run.id,run.bot_id])? == 1, "This task is no longer running");
        crate::routine_completion::reveal_monitor_chat(&tx, &run.id)?;
        tx.execute("INSERT OR IGNORE INTO chats(id,name,members) SELECT ?1,name,json_array(id) FROM bots WHERE id=?2",params![destination,run.bot_id])?;
        ensure!(tx.query_row("SELECT EXISTS(SELECT 1 FROM chats WHERE id=? AND archived=0 AND bot_only=0)", [&destination], |r|r.get::<_,bool>(0))?, "Open the private conversation with this bot first");
        tx.execute("INSERT INTO secret_requests(id,run_id,chat_id,bot_id,body,status,created) VALUES(?,?,?,?,?,'pending',?)", params![id, run.id, destination, run.bot_id, body.to_string(), db::now()])?;
        tx.execute("INSERT INTO chat_messages(chat_id,sender,body,kind,run_id,created) VALUES(?,?,?,'secret_request',?,?)", params![destination, run.bot_id, id, run.id, db::now()])?;
        tx.execute("INSERT INTO events(run_id,kind,body,created) VALUES(?,'secret_request',?,?)", params![run.id, json!({"id":id,"title":body["title"]}).to_string(), db::now()])?;
        tx.commit()?;
    }
    Ok(())
}

/// The bot's tool call: shows the card and waits for the person.
pub async fn request(app: &App, run: &Run, args: &Value) -> Result<Value> {
    let body = validate(args)?;
    let id = db::id();
    begin(app,run,&id,&body)?;
    let started = Instant::now();
    loop {
        if let Some(answer) = STORE.lock().unwrap().answers.remove(&id) {
            return Ok(json!({"text":serde_json::to_string(&json!({
                "entered": true,
                "fields": answer,
                "instruction": "The person entered these securely. Secret values are never shown to you and are not saved: they stay in memory for this task only (up to 30 minutes). Use a reference with computer_type {\"secret_ref\":\"secret:…\"} to type it into the focused field, or guest_exec {\"secrets\":{\"ENV_NAME\":\"secret:…\"}} to expose it as an environment variable for one foreground command. Do not print, echo, log or write it to files, memory or chat unless the person explicitly asked you to store it there. Output that contains it is shown as [secret hidden]."
            }))?}));
        }
        let status = app.db.0.lock().unwrap().query_row("SELECT status FROM secret_requests WHERE id=?", [&id], |r| r.get::<_, String>(0))?;
        match status.as_str() {
            "declined" => return Ok(json!({"failed":true,"text":"The person declined to enter this. Nothing was provided. Do not ask again for the same value unless they ask you to; continue without it or explain what is blocked."})),
            // The answer is published just after the DB transaction commits.
            "pending" | "submitted" => {}
            other => bail!("This secure entry is no longer waiting ({other}). Nothing was provided."),
        }
        if app.db.cancelled(&run.id) {
            finish(&app.db, &id, "pending", "cancelled")?;
            bail!("Run cancelled");
        }
        if app.db.pushed_followups_pending(&run.id)? {
            finish(&app.db, &id, "pending", "cancelled")?;
            bail!("The person sent a new message instead of entering this. Nothing was provided. Finish this response now so their message can be delivered.");
        }
        if started.elapsed() > WAIT {
            finish(&app.db, &id, "pending", "expired")?;
            bail!("Nobody entered this within 30 minutes. Nothing was provided.");
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The person's answer. Values go to memory only; nothing here may echo them.
pub fn submit(app: &App, id: &str, input: &Value) -> Result<Value> {
    let card = record(&app.db.0.lock().unwrap(), id).context("This secure entry was not found")?;
    if card.get("interaction").is_some() {
        return crate::sign_in::respond(app, id, &card, input);
    }
    if input["action"] == "decline" {
        if card["status"] == "declined" { return Ok(card); }
        ensure!(finish(&app.db, id, "pending", "declined")?, "This secure entry is no longer waiting");
        return record(&app.db.0.lock().unwrap(), id);
    }
    ensure!(input["action"] == "submit", "Unknown action");
    ensure!(card["status"] == "pending", "This secure entry is no longer waiting");
    let run_status = app.db.run(card["run_id"].as_str().unwrap_or(""))?.status;
    ensure!(run_status == "awaiting_user", "This task is no longer waiting for this");
    let values = input["values"].as_object().context("Enter every value")?;
    let mut answer = serde_json::Map::new();
    let mut held = Vec::new();
    for f in card["fields"].as_array().into_iter().flatten() {
        let name = f["name"].as_str().unwrap_or("");
        let value = values.get(name).and_then(Value::as_str).unwrap_or("");
        let value = if f["kind"] == "code" { value.trim() } else { value };
        ensure!(!value.is_empty(), "Enter every value");
        ensure!(value.len() <= 8192 && !value.chars().any(char::is_control), "Values must be a single line of at most 8 KB");
        if f["kind"] == "text" {
            answer.insert(name.into(), json!({"value":value}));
        } else {
            let reference = format!("{PREFIX}{}", uuid::Uuid::new_v4().simple());
            answer.insert(name.into(), json!({"secret_ref":reference,"label":f["label"]}));
            held.push((reference, f["label"].as_str().unwrap_or("").to_owned(), value.to_owned()));
        }
    }
    ensure!(values.len() == answer.len(), "Unexpected value");
    // Mark first so a concurrent submit cannot also deliver.
    ensure!(finish(&app.db, id, "pending", "submitted")?, "This secure entry is no longer waiting");
    let mut store = STORE.lock().unwrap();
    sweep(&mut store);
    for (reference, label, value) in held {
        store.held.insert(reference, Held { run_id: card["run_id"].as_str().unwrap_or("").into(), bot_id: card["bot_id"].as_str().unwrap_or("").into(), label, value, expires: Instant::now() + HOLD });
    }
    store.answers.insert(id.into(), Value::Object(answer));
    drop(store);
    record(&app.db.0.lock().unwrap(), id)
}

fn lookup(run: &Run, reference: &str) -> Result<(String, String)> {
    let mut store = STORE.lock().unwrap();
    sweep(&mut store);
    match store.held.get(reference) {
        Some(h) if h.run_id == run.id && h.bot_id == run.bot_id => Ok((h.value.clone(), h.label.clone())),
        _ => bail!("Secret reference {reference} is not available. References last for the task that requested them (up to 30 minutes) and are lost if Kindred restarts. Ask again with request_secret if the person still wants this."),
    }
}

fn references(name: &str, args: &Value) -> Vec<(Option<String>, String)> {
    match name {
        "computer_type" => args["secret_ref"].as_str().map(|r| vec![(None, r.to_owned())]).unwrap_or_default(),
        "guest_exec" => args["secrets"].as_object().map(|m| m.iter().map(|(k, v)| (Some(k.clone()), v.as_str().unwrap_or("").to_owned())).collect()).unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// Early check, before approval: references exist and the call shape is allowed.
pub fn check(run: &Run, name: &str, args: &Value) -> Result<()> {
    if args.get("secret_ref").is_some() {
        ensure!(name == "computer_type", "secret_ref is only accepted by computer_type");
        ensure!(args["secret_ref"].is_string(), "secret_ref must be a string");
        ensure!(args.get("text").is_none_or(|t| t.as_str() == Some("")), "Use either text or secret_ref, not both");
    }
    if let Some(secrets) = args.get("secrets") {
        ensure!(name == "guest_exec", "secrets are only accepted by guest_exec");
        ensure!(args["background"] != true, "Secrets are only available to foreground commands, so they are never saved with a background job");
        let map = secrets.as_object().context("secrets maps environment variable names to secret: references")?;
        ensure!(map.len() <= 8, "Pass at most 8 secrets");
        for (k, v) in map {
            ensure!(!k.is_empty() && k.len() <= 64 && k.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_') && !k.as_bytes()[0].is_ascii_digit(), "Environment variable names use A-Z, 0-9 and _");
            ensure!(v.is_string(), "Each secret must be a secret: reference");
        }
    }
    for (_, reference) in references(name, args) {
        lookup(run, &reference)?;
    }
    Ok(())
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Substitutes values into the guest call; returns them for redaction.
pub fn apply(run: &Run, name: &str, args: &mut Value) -> Result<Vec<String>> {
    let refs = references(name, args);
    if refs.is_empty() { return Ok(Vec::new()); }
    let mut values = Vec::new();
    let mut exports = String::new();
    for (env, reference) in refs {
        let (value, _) = lookup(run, &reference)?;
        match env {
            None => args["text"] = json!(value),
            Some(env) => exports.push_str(&format!("export {env}={}; ", quote(&value))),
        }
        values.push(value);
    }
    if let Some(o) = args.as_object_mut() {
        o.remove("secret_ref");
        o.remove("secrets");
    }
    if !exports.is_empty() {
        let command = args["command"].as_str().unwrap_or("").to_owned();
        args["command"] = json!(format!("{exports}{command}"));
    }
    Ok(values)
}

pub fn redact_text(text: &str, values: &[String]) -> String {
    let mut out = text.to_owned();
    for v in values.iter().filter(|v| v.len() >= 3) {
        out = out.replace(v.as_str(), HIDDEN);
    }
    out
}
pub fn redact(value: &mut Value, values: &[String]) {
    if values.is_empty() { return; }
    match value {
        Value::String(s) => *s = redact_text(s, values),
        Value::Array(a) => a.iter_mut().for_each(|v| redact(v, values)),
        Value::Object(o) => o.iter_mut().filter(|(k, _)| k.as_str() != "image").for_each(|(_, v)| redact(v, values)),
        _ => {}
    }
}

/// Scrubs an error's text while keeping its type for receipt handling.
pub fn redact_error(error: anyhow::Error, values: &[String]) -> anyhow::Error {
    let text = format!("{error:#}");
    if !values.iter().any(|v| v.len() >= 3 && text.contains(v.as_str())) { return error; }
    if let Some(uncertain) = error.downcast_ref::<crate::vm::UncertainGuestEffect>() {
        return crate::vm::UncertainGuestEffect { timed_out: uncertain.timed_out, detail: redact_text(&uncertain.detail, values) }.into();
    }
    anyhow::anyhow!(redact_text(&text, values))
}

/// Values held for a run, for scrubbing output of commands that did not name them.
pub fn held_for(run: &Run) -> Vec<String> {
    let mut store = STORE.lock().unwrap();
    sweep(&mut store);
    store.held.values().filter(|h| h.run_id == run.id && h.bot_id == run.bot_id).map(|h| h.value.clone()).collect()
}

/// Drops a finished run's values early.
pub fn forget_run(run_id: &str) {
    let mut store = STORE.lock().unwrap();
    store.held.retain(|_, h| h.run_id != run_id);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{app, bot};

    fn waiting(app: &App) -> (Run, String) {
        let b = bot(&app.db, "codex");
        app.db.queue(&b.id, "Sign in", 0).unwrap();
        let run = app.db.claim_bot(&b.id).unwrap().unwrap();
        (run, b.id)
    }
    fn args() -> Value {
        json!({"title":"Sign in to Example","reason":"Needed to finish setup","fields":[{"name":"username","label":"Email","kind":"text"},{"name":"password","label":"Password","kind":"password"}]})
    }

    #[test]
    fn validation_requires_a_secret_field_and_rejects_bad_shapes() {
        assert!(validate(&args()).is_ok());
        assert!(validate(&json!({"title":"x","fields":[{"name":"u","label":"User","kind":"text"}]})).is_err());
        assert!(validate(&json!({"title":"x","fields":[]})).is_err());
        assert!(validate(&json!({"title":"x","fields":[{"name":"Bad Name","label":"k"}]})).is_err());
        assert!(validate(&json!({"title":"x","url":"http://plain.example","fields":[{"name":"k","label":"Key","kind":"api_key"}]})).is_err());
        assert!(validate(&json!({"title":"x","fields":[{"name":"k","label":"Key","kind":"bogus"}]})).is_err());
    }

    #[tokio::test]
    async fn entered_values_never_reach_the_database_and_resolve_only_for_their_run() {
        let app = std::sync::Arc::new(app());
        let (run, _) = waiting(&app);
        let waiter = { let app = app.clone(); let run = run.clone(); tokio::spawn(async move { request(&app, &run, &args()).await }) };
        let id = loop {
            if let Some(id) = app.db.0.lock().unwrap().query_row("SELECT id FROM secret_requests WHERE run_id=?", [&run.id], |r| r.get::<_, String>(0)).optional().unwrap() { break id; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(app.db.run(&run.id).unwrap().status, "awaiting_user");
        assert!(submit(&app, &id, &json!({"action":"submit","values":{"username":"me@example.invalid","password":"hunter2-SECRET"}})).is_ok());
        assert!(submit(&app, &id, &json!({"action":"submit","values":{"username":"x","password":"again"}})).is_err());
        let result = waiter.await.unwrap().unwrap();
        let text = result["text"].as_str().unwrap();
        assert!(!text.contains("hunter2-SECRET") && text.contains("me@example.invalid"));
        assert_eq!(app.db.run(&run.id).unwrap().status, "running");
        // No table, event or chat row holds the value.
        let dump: String = app.db.0.lock().unwrap().query_row("SELECT group_concat(body) FROM (SELECT body FROM events UNION ALL SELECT body FROM chat_messages UNION ALL SELECT body FROM secret_requests)", [], |r| r.get(0)).unwrap();
        assert!(!dump.contains("hunter2-SECRET"));
        let parsed: Value = serde_json::from_str(text).unwrap();
        let reference = parsed["fields"]["password"]["secret_ref"].as_str().unwrap().to_owned();
        // Typing substitutes the value; another run cannot use the reference.
        let mut type_args = json!({"secret_ref":reference});
        check(&run, "computer_type", &type_args).unwrap();
        let values = apply(&run, "computer_type", &mut type_args).unwrap();
        assert_eq!(type_args["text"], "hunter2-SECRET");
        assert!(type_args.get("secret_ref").is_none());
        let mut other = run.clone(); other.id = "another-run".into();
        assert!(check(&other, "computer_type", &json!({"secret_ref":reference})).is_err());
        // Shell use exports it for one command and output is scrubbed.
        let mut exec = json!({"command":"deploy --quiet","secrets":{"API_TOKEN":reference}});
        check(&run, "guest_exec", &exec).unwrap();
        assert!(check(&run, "guest_exec", &json!({"command":"x","background":true,"secrets":{"API_TOKEN":reference}})).is_err());
        apply(&run, "guest_exec", &mut exec).unwrap();
        assert_eq!(exec["command"], "export API_TOKEN='hunter2-SECRET'; deploy --quiet");
        let mut output = json!({"text":"token=hunter2-SECRET ok","image":"hunter2-SECRET"});
        redact(&mut output, &values);
        assert_eq!(output["text"], "token=[secret hidden] ok");
        forget_run(&run.id);
        assert!(check(&run, "computer_type", &json!({"secret_ref":reference})).is_err());
    }

    #[tokio::test]
    async fn decline_and_new_message_end_the_wait_without_values() {
        let app = std::sync::Arc::new(app());
        let (run, _) = waiting(&app);
        let waiter = { let app = app.clone(); let run = run.clone(); tokio::spawn(async move { request(&app, &run, &args()).await }) };
        let id = loop {
            if let Some(id) = app.db.0.lock().unwrap().query_row("SELECT id FROM secret_requests WHERE run_id=?", [&run.id], |r| r.get::<_, String>(0)).optional().unwrap() { break id; }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert_eq!(submit(&app, &id, &json!({"action":"decline"})).unwrap()["status"], "declined");
        let result = waiter.await.unwrap().unwrap();
        assert_eq!(result["failed"], true);
        assert_eq!(app.db.run(&run.id).unwrap().status, "running");
        assert!(submit(&app, &id, &json!({"action":"submit","values":{"username":"a","password":"b"}})).is_err());
    }

    #[test]
    fn errors_are_scrubbed_but_keep_their_receipt_type() {
        let values = vec!["s3cret-value".to_owned()];
        let e = redact_error(crate::vm::UncertainGuestEffect { timed_out: true, detail: "export K='s3cret-value'".into() }.into(), &values);
        let u = e.downcast_ref::<crate::vm::UncertainGuestEffect>().unwrap();
        assert!(u.timed_out && !u.detail.contains("s3cret-value"));
        assert!(!redact_error(anyhow::anyhow!("guest: s3cret-value"), &values).to_string().contains("s3cret-value"));
    }
    #[test]
    fn quoting_survives_shell_metacharacters() {
        assert_eq!(quote("a'b$c\"d"), "'a'\\''b$c\"d'");
    }
}
