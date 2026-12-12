//! A Slack monitor can answer a received event through its own installation.
//! The provider chooses the event and proposes text, never a sending identity
//! or a destination outside that event.
use super::*;
use crate::{
    connector_artifacts as cards,
    db::{Bot, Run},
    routine_completion,
};
use ring::digest::{SHA256, digest};

pub(super) fn migrate(c: &Connection) -> Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS slack_reply_targets(
           watch_id TEXT NOT NULL, message_key TEXT NOT NULL, account_id TEXT NOT NULL,
           binding BLOB NOT NULL, attempted_by TEXT REFERENCES runs(id), sent_ts TEXT,
           PRIMARY KEY(watch_id,message_key),
           FOREIGN KEY(watch_id,message_key) REFERENCES slack_receipts(watch_id,message_key) ON DELETE CASCADE);
         CREATE UNIQUE INDEX IF NOT EXISTS slack_one_reply ON slack_reply_targets(account_id,message_key)
           WHERE attempted_by IS NOT NULL;
         CREATE INDEX IF NOT EXISTS slack_reply_run ON slack_reply_targets(attempted_by)
           WHERE sent_ts IS NOT NULL;",
    )?;
    Ok(())
}

pub fn reply_spec() -> Value {
    json!({
        "type":"function","name":"slack_reply",
        "description":"Reply directly through the monitored Slack identity to one can_reply=true event. Copy channel_id and message_ts from that event. Kindred preserves the channel or thread. Only one send per event. Do not retry or switch sources.",
        "inputSchema":{"type":"object","properties":{
            "channel_id":{"type":"string"},"message_ts":{"type":"string"},
            "text":{"type":"string","minLength":1,"maxLength":4000}
        },"required":["channel_id","message_ts","text"],"additionalProperties":false}
    })
}

fn writable(scopes: &[String]) -> bool {
    scopes.iter().any(|s| s == "chat:write")
}

// Bind the exact receipt to the account revision and monitor at ingestion.
// Dynamic connection health and unrelated scope changes are not identities.
fn binding(a: &Account, w: &Watch, receipt: &str) -> Result<Vec<u8>> {
    let bytes = serde_json::to_vec(&(
        &a.id,
        &a.revision,
        &a.team_id,
        &a.user_id,
        &a.bot_id,
        &a.app_id,
        w,
        receipt,
    ))?;
    Ok(digest(&SHA256, &bytes).as_ref().to_vec())
}

pub(super) fn remember(
    c: &Connection,
    a: &Account,
    w: &Watch,
    key: &str,
    receipt: &str,
) -> Result<()> {
    // A later scope upgrade must never grant retroactive send rights.
    if writable(&a.scopes) {
        c.execute("INSERT INTO slack_reply_targets(watch_id,message_key,account_id,binding) VALUES(?,?,?,?)",
            params![w.id,key,a.id,binding(a,w,receipt)?])?;
    }
    Ok(())
}

pub(super) struct Target {
    pub(super) key: String,
    watch: String,
    bot: String,
    account: Account,
    binding: Vec<u8>,
    channel: String,
    message: String,
    thread: Option<String>,
}

pub(super) fn targets(c: &Connection, run: &str) -> Result<Vec<Target>> {
    let Some(root) = routine_completion::root(c, run)? else {
        return Ok(vec![]);
    };
    let pair: Option<(String, String)> = c
        .query_row(
            "SELECT w.body,a.body FROM slack_runs s
         JOIN slack_watches w ON w.id=s.watch_id
         JOIN slack_accounts a ON a.id=w.account_id
         JOIN runs r ON r.id=? AND r.bot_id=w.bot_id
         JOIN bots b ON b.id=w.bot_id
         WHERE s.run_id=? AND r.status IN ('queued','running')
           AND COALESCE(json_extract(b.profile,'$.archived'),0)=0",
            params![run, root],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((watch, account)) = pair else {
        return Ok(vec![]);
    };
    let w: Watch = serde_json::from_str(&watch)?;
    let a: Account = serde_json::from_str(&account)?;
    if !w.enabled
        || w.account_id != a.id
        || a.status != "connected"
        || !writable(&a.scopes)
        || inactive(c)?
        || !routine_completion::current(c, run)?
    {
        return Ok(vec![]);
    }
    let mut statement = c.prepare(
        "SELECT r.message_key,r.body,t.binding FROM slack_receipts r
         JOIN slack_reply_targets t USING(watch_id,message_key)
         WHERE r.watch_id=? AND r.run_id=? AND t.account_id=?
           AND NOT EXISTS(SELECT 1 FROM slack_reply_targets x WHERE x.account_id=t.account_id
                          AND x.message_key=t.message_key AND x.attempted_by IS NOT NULL)",
    )?;
    let rows = statement.query_map(params![w.id, root, a.id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Vec<u8>>(2)?,
        ))
    })?;
    let mut result = Vec::new();
    for row in rows {
        let (key, body, stamp) = row?;
        if binding(&a, &w, &body)? != stamp {
            continue;
        }
        let event: Value = serde_json::from_str(&body)?;
        let channel = event["channel_id"]
            .as_str()
            .context("Missing Slack channel")?;
        let message = event["message_ts"]
            .as_str()
            .context("Missing Slack message timestamp")?;
        let thread = event["thread_ts"]
            .as_str()
            .context("Missing Slack thread timestamp")?;
        ensure!(
            event["team_id"] == a.team_id
                && valid_id(channel, b"CGD")
                && valid_ts(message)
                && valid_ts(thread)
                && key == format!("{channel}:{message}"),
            "Invalid Slack receipt"
        );
        result.push(Target {
            key,
            watch: w.id.clone(),
            bot: w.bot_id.clone(),
            account: a.clone(),
            binding: stamp,
            channel: channel.into(),
            message: message.into(),
            thread: (thread != message).then(|| thread.to_owned()),
        });
    }
    Ok(result)
}

pub fn can_reply(c: &Connection, run: &str) -> Result<bool> {
    Ok(!targets(c, run)?.is_empty())
}

pub fn replied(c: &Connection, run: &str) -> Result<bool> {
    let Some(root) = routine_completion::root(c, run)? else {
        return Ok(false);
    };
    Ok(c.query_row(
        "SELECT EXISTS(SELECT 1 FROM routine_execution e JOIN slack_reply_targets t
        ON t.attempted_by=e.run_id WHERE e.root_run_id=? AND t.sent_ts IS NOT NULL)",
        [root],
        |r| r.get(0),
    )?)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    channel_id: String,
    message_ts: String,
    text: String,
}

fn validate_text(text: &str) -> Result<()> {
    ensure!(
        !text.trim().is_empty()
            && text.chars().count() <= 4000
            && !text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
        "Use 1–4000 characters for the Slack reply"
    );
    Ok(())
}

impl Target {
    fn arguments(&self, text: &str) -> Value {
        let mut input = json!({"channel_id":self.channel,"message_ts":self.message,"text":text});
        if let Some(ts) = &self.thread {
            input["thread_ts"] = json!(ts);
        }
        input
    }
    fn check(&self, c: &Connection, run: &Run) -> Result<()> {
        ensure!(
            targets(c, &run.id)?
                .iter()
                .any(|t| t.binding == self.binding && t.key == self.key),
            "Slack event already handled or monitoring permissions changed. Do not retry or switch accounts."
        );
        Ok(())
    }
}

pub async fn reply(app: &App, bot: &Bot, run: &Run, args: &Value) -> Result<Value> {
    reply_at(app, bot, run, args, transport::API).await
}

async fn reply_at(app: &App, bot: &Bot, run: &Run, args: &Value, base: &str) -> Result<Value> {
    let proposal: Proposal =
        serde_json::from_value(args.clone()).context("Invalid Slack reply inputs")?;
    validate_text(&proposal.text)?;
    ensure!(
        bot.id == run.bot_id,
        "This Slack event belongs to another bot"
    );
    let target=targets(&app.db.0.lock().unwrap(),&run.id)?.into_iter()
        .find(|t|t.bot==bot.id && t.channel==proposal.channel_id && t.message==proposal.message_ts)
        .context("No eligible Slack event. The monitor needs chat:write and an unhandled event from this turn. Do not retry or use another connector.")?;
    let a = &target.account;
    let mut review = json!({
        "origin":"slack-monitor","account_key":a.id,"connector_key":"slack",
        "connection":"Slack","account_name":format!("{} · {}",a.user_name,a.team_name),
        "tool_name":"slack_reply","arguments":target.arguments(&proposal.text),
        "read_only":false,"permission_persistence_available":false
    });
    let id = cards::create(&app.db, run, &review)?;
    review["artifact_id"] = json!(id);
    let outcome:Result<Value>=async {
        if !cards::review(app,bot,run,"slack_reply",&mut review,false).await? {
            app.db.0.lock().unwrap().execute(
                "DELETE FROM slack_reply_targets WHERE watch_id=? AND message_key=? AND binding=? AND attempted_by IS NULL",
                params![target.watch,target.key,target.binding])?;
            return Ok(json!({"failed":true,"text":"The user declined this Slack reply. Do not retry or switch sources."}));
        }
        deliver(app,run,&target,&review,base).await
    }.await;
    let value = outcome.unwrap_or_else(|error| json!({"failed":true,"text":error.to_string()}));
    cards::complete(&app.db, &id, &value, value["failed"] == true)?;
    Ok(value)
}

async fn deliver(app: &App, run: &Run, t: &Target, review: &Value, base: &str) -> Result<Value> {
    let text = review["arguments"]["text"]
        .as_str()
        .context("Missing Slack reply text")?;
    validate_text(text)?;
    ensure!(
        review["arguments"] == t.arguments(text),
        "The Slack destination changed during review"
    );

    // Monitor changes and reconnections take this lock too. Never hold it
    // while a human is reviewing the draft, or the SQLite lock across I/O.
    let _lock = app.slack_lock.lock().await;
    t.check(&app.db.0.lock().unwrap(), run)?;
    let a = &t.account;
    let key = credentials(app, &a.id)?;
    let (identity, scopes) = transport::api_at(&key.access_token, "auth.test", &[], base).await?;
    ensure!(
        identity["team_id"] == a.team_id
            && identity["user_id"] == a.user_id
            && identity["bot_id"].as_str().unwrap_or("") == a.bot_id,
        "Slack identity changed. Nothing was sent. Reconnect the monitored account."
    );
    ensure!(
        writable(&scopes),
        "Slack replies are on hold. Reauthorize the monitored account with chat:write."
    );
    ensure!(
        !app.db.pushed_followups_pending(&run.id)?,
        "Task interrupted before sending"
    );
    cards::dispatch(&app.db, run, review)?;
    app.db.event(
        &run.id,
        "tool_started",
        json!({"tool":"slack_reply","args":review}),
    )?;

    // Commit before transmitting. A lost response, restart or concurrent
    // continuation must not cause a second post, even with different text.
    {
        let mut c = app.db.0.lock().unwrap();
        let tx = c.transaction()?;
        t.check(&tx, run)?;
        let changed = tx.execute(
            "UPDATE slack_reply_targets SET attempted_by=?
            WHERE watch_id=? AND message_key=? AND binding=? AND attempted_by IS NULL",
            params![run.id, t.watch, t.key, t.binding],
        )?;
        ensure!(changed == 1, "This Slack event has already been handled");
        tx.commit()?;
    }
    let mut fields = vec![
        ("channel", t.channel.as_str()),
        ("text", text),
        ("unfurl_links", "false"),
        ("unfurl_media", "false"),
    ];
    if let Some(thread) = &t.thread {
        fields.push(("thread_ts", thread.as_str()));
    }
    const UNKNOWN: &str =
        "Slack delivery could not be confirmed. Do not retry or use another connector.";
    let (receipt, _) = transport::api_at(&key.access_token, "chat.postMessage", &fields, base)
        .await
        .map_err(|_| anyhow::anyhow!(UNKNOWN))?;
    let ts = receipt["ts"]
        .as_str()
        .filter(|ts| valid_ts(ts))
        .context(UNKNOWN)?;
    ensure!(receipt["channel"] == t.channel, UNKNOWN);
    let updated = app
        .db
        .0
        .lock()
        .unwrap()
        .execute(
            "UPDATE slack_reply_targets SET sent_ts=?
        WHERE watch_id=? AND message_key=? AND attempted_by=? AND sent_ts IS NULL",
            params![ts, t.watch, t.key, run.id],
        )
        .context(UNKNOWN)?;
    ensure!(updated == 1, UNKNOWN);
    Ok(
        json!({"text":"Reply delivered in Slack. Finish quietly unless a separate Kindred alert was requested.",
        "channel_id":t.channel,"ts":ts}),
    )
}

#[cfg(test)]
mod tests;
