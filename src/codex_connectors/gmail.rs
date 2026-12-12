//! Read-only Gmail monitors over the same guarded Codex app RPC as chat.
//! A selector identifies a mailbox. It does not authorize use of the app.
use super::{auxiliary, inventory};
use crate::{connector_policy, db::Run, mail_watch::Watch, rpc::Rpc, runtime::App};
use anyhow::{Context, Result, ensure};
use ring::digest::{SHA256, digest};
use rusqlite::Connection;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, Instant},
};

#[cfg(all(test, unix))]
mod tests;

const PROFILE: &str = "gmail.get_profile";
const SEARCH: &str = "gmail.search_email_ids";
const READ: &str = "gmail.read_email";
const PREFIX: &str = "codex_gmail_";
const UNAVAILABLE: &str =
    "Check this bot's Codex Gmail connection and automatic read access in Connections.";
const CHANGED: &str = "The Codex Gmail account or its permissions changed. Refresh Connections and check this monitor.";

pub fn is_account(id: &str) -> bool {
    id.starts_with(PREFIX)
}

#[derive(Clone, Deserialize)]
struct Link {
    link_id: String,
    #[serde(default)]
    link_name: Option<String>,
    #[serde(default)]
    profile_id: Option<String>,
    profile_email: String,
}

impl Link {
    fn id(&self, slot: &str, account: &str, app_id: &str) -> String {
        // Keep raw link/profile IDs inside the connector. A label edit is safe;
        // a different account, provider slot or relink gets a different ID.
        let key = json!([
            slot,
            account,
            app_id,
            self.link_id,
            self.profile_id,
            self.profile_email
        ]);
        let hash = digest(&SHA256, key.to_string().as_bytes());
        format!(
            "{PREFIX}{}",
            hash.as_ref()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        )
    }
}

fn tool<'a>(row: &'a Value, name: &str) -> Option<&'a Value> {
    let t = row["tool_schemas"]
        .as_array()?
        .iter()
        .find(|t| t["name"] == name)?;
    let binding = &t["runtime_binding"];
    (t["read_only"] == true
        && binding["app_id"] == row["app_id"]
        && binding["link_id"].is_string()
        && binding["link_selector"] == t["inputSchema"]["properties"]["link_id"]
        && binding["link_selector"]["type"] == "string")
        .then_some(t)
}

// Multiplexed Gmail tools currently advertise a JSON list inside the link_id
// description. Never infer a default mailbox from the app's own _meta.link_id.
fn links(row: &Value) -> Option<Vec<Link>> {
    if row["origin"] != "codex-account"
        || row["server"] != "codex_apps"
        || row["status"] != "connected"
        || row["execution_available"] != true
        || row["linked_account_verified"] != true
        || row["provider_requires_review"] != false
        || row["permission_persistence_available"] != true
    {
        return None;
    }
    let mut mailboxes: Option<Vec<Link>> = None;
    let mut allowed = Vec::new();
    for name in [PROFILE, SEARCH, READ] {
        let selector = &tool(row, name)?["runtime_binding"]["link_selector"];
        let choices = selector.get("enum");
        if let Some(values) = choices {
            allowed.push(values.as_array()?);
        }
        let desc = selector["description"].as_str().unwrap_or("");
        let Some(start) = desc.find('[') else {
            choices?;
            continue;
        };
        let mut parsed: Vec<Link> = serde_json::Deserializer::from_str(&desc[start..])
            .into_iter()
            .next()?
            .ok()?;
        let mut seen = HashSet::new();
        for link in &mut parsed {
            let email = &mut link.profile_email;
            if email.len() > 320
                || !email.contains('@')
                || email.chars().any(|c| c.is_whitespace() || c.is_control())
                || link.link_id.is_empty()
                || link.link_id.len() > 256
                || !seen.insert(link.link_id.clone())
            {
                return None;
            }
            email.make_ascii_lowercase();
        }
        if let Some(existing) = &mut mailboxes {
            existing.retain(|a| {
                parsed.iter().any(|b| {
                    a.link_id == b.link_id
                        && a.profile_id == b.profile_id
                        && a.profile_email == b.profile_email
                })
            });
        } else {
            mailboxes = Some(parsed);
        }
    }
    let mut result = mailboxes?;
    result.retain(|l| {
        allowed
            .iter()
            .all(|values| values.iter().any(|v| v == &l.link_id))
    });
    Some(result)
}

#[derive(PartialEq)]
struct Binding {
    slot: String,
    account: String,
    app_id: String,
    connector: String,
    link: String,
    email: String,
}

struct Mailbox {
    owner: String,
    id: String,
    binding: Binding,
    name: String,
    permitted: bool,
}

// Resolve the current bot, provider slot, runtime grant and mailbox together.
// The settings page can show a disabled mailbox. Bot tools see only usable ones.
fn catalogue(c: &Connection, bot: Option<&str>) -> Result<Vec<Mailbox>> {
    let mut q = c.prepare("SELECT b.id, coalesce(json_extract(b.profile,'$.provider_account_id'),''), cc.account_key, app.value
      FROM bots b JOIN connector_catalogue cc ON cc.origin='codex-account'||coalesce(':'||nullif(json_extract(b.profile,'$.provider_account_id'),''),'')
      JOIN json_each(cc.connections) app
      WHERE b.provider='codex' AND NOT coalesce(json_extract(b.profile,'$.archived'),0)
        AND NOT coalesce(json_extract(b.profile,'$.deleted'),0) AND (?1 IS NULL OR b.id=?1)
        AND lower(json_extract(app.value,'$.display_name'))='gmail' ORDER BY b.id")?;
    let mut rows = q.query([bot])?;
    let mut result = Vec::new();
    while let Some(row) = rows.next()? {
        let owner: String = row.get(0)?;
        let slot: String = row.get(1)?;
        let account: String = row.get(2)?;
        let app: Value = serde_json::from_str(&row.get::<_, String>(3)?)?;
        let Some(links) = links(&app) else { continue };
        let connector = app["connector_key"].as_str().context(UNAVAILABLE)?;
        let app_id = app["app_id"].as_str().context(UNAVAILABLE)?;
        let permitted =
            connector_policy::permission(c, &owner, "codex-account", &account, connector)?;
        if bot.is_some() && !permitted {
            continue;
        }
        for link in links {
            let id = link.id(&slot, &account, app_id);
            let label = link
                .link_name
                .filter(|s| {
                    !s.trim().is_empty() && s.len() <= 320 && !s.chars().any(char::is_control)
                })
                .unwrap_or_else(|| link.profile_email.clone());
            let binding = Binding {
                slot: slot.clone(),
                account: account.clone(),
                app_id: app_id.into(),
                connector: connector.into(),
                link: link.link_id,
                email: link.profile_email,
            };
            result.push(Mailbox {
                owner: owner.clone(),
                id,
                binding,
                name: label,
                permitted,
            });
        }
    }
    Ok(result)
}

pub fn accounts(c: &Connection, bot: Option<&str>) -> Result<Vec<Value>> {
    let mut accounts = BTreeMap::new();
    for Mailbox {
        owner,
        id,
        binding,
        name,
        permitted,
    } in catalogue(c, bot)?
    {
        let item=accounts.entry(id.clone()).or_insert_with(|| json!({
            "id":id,"name":name,"email":binding.email,"source":"codex","status":"disconnected","bot_ids":[]
        }));
        if permitted {
            item["status"] = json!("connected");
            item["bot_ids"].as_array_mut().unwrap().push(json!(owner));
        }
    }
    Ok(accounts.into_values().collect())
}

fn resolve(c: &Connection, bot: &str, id: &str) -> Result<Binding> {
    catalogue(c, Some(bot))?
        .into_iter()
        .find(|m| m.id == id)
        .map(|m| m.binding)
        .context(UNAVAILABLE)
}

pub fn permitted(c: &Connection, w: &Watch) -> bool {
    resolve(c, &w.input.bot_id, &w.input.account_id).is_ok()
}

pub(crate) type Sessions = HashMap<String, Session>;

pub(crate) struct Session {
    rpc: Rpc,
    thread: String,
    used: Instant,
    opened: Instant,
}

pub fn prune(app: &App) {
    if let Ok(mut sessions) = app.codex_mail.try_lock() {
        sessions.retain(|_, s| {
            s.used.elapsed() < Duration::from_secs(45)
                && s.opened.elapsed() < Duration::from_secs(300)
        });
    }
}

enum Action<'a> {
    Profile,
    Search(i64),
    Read(&'a Run, &'a str),
}

fn payload(mut reply: Value) -> Result<Value> {
    ensure!(
        reply["isError"].is_null() || reply["isError"] == false,
        "Codex Gmail could not complete the read. Check its connection."
    );
    if reply["structuredContent"].is_object() {
        return Ok(reply["structuredContent"].take());
    }
    let invalid = "Codex Gmail returned an invalid response";
    let content = reply["content"].as_array().context(invalid)?;
    ensure!(content.len() == 1 && content[0]["type"] == "text", invalid);
    serde_json::from_str(content[0]["text"].as_str().context(invalid)?).context(invalid)
}

impl Session {
    async fn open(app: &App, sessions: &mut Sessions, slot: &str) -> Result<Self> {
        if let Some(session) = sessions.remove(slot) {
            return Ok(session);
        }
        let mut rpc = Rpc::connect(&app.config.vm, slot)
            .await
            .context(UNAVAILABLE)?;
        let thread = auxiliary(&mut rpc).await.context(UNAVAILABLE)?;
        Ok(Self {
            rpc,
            thread,
            used: Instant::now(),
            opened: Instant::now(),
        })
    }

    async fn call(&mut self, row: &Value, name: &str, args: Value) -> Result<Value> {
        let schema = tool(row, name).context(CHANGED)?;
        crate::composio::validate_arguments(&schema["inputSchema"], &args).context(CHANGED)?;
        let reply = self
            .rpc
            .request_guarded(
                "mcpServer/tool/call",
                json!({
                    "server":"codex_apps","threadId":self.thread,"tool":name,"arguments":args
                }),
            )
            .await
            .context(UNAVAILABLE)?;
        payload(reply)
    }
}

async fn request(app: &App, bot: &str, id: &str, action: Action<'_>) -> Result<Value> {
    tokio::time::timeout(Duration::from_secs(30), execute(app, bot, id, action))
        .await
        .context("Codex Gmail check timed out")?
}

async fn execute(app: &App, bot: &str, id: &str, action: Action<'_>) -> Result<Value> {
    crate::vm_maintenance::available(&app.db)?;
    let mut sessions = app.codex_mail.lock().await;
    let selected = resolve(&app.db.0.lock().unwrap(), bot, id)?;
    let check = || -> Result<()> {
        ensure!(
            !app.account_disabled() && app.db.transfer_status()?.is_null(),
            "Workspace unavailable"
        );
        if let Action::Read(run, _) = action {
            ensure!(
                app.db.run(&run.id)?.status == "running",
                "This inbox check is no longer active"
            );
        }
        ensure!(
            resolve(&app.db.0.lock().unwrap(), bot, id)? == selected,
            CHANGED
        );
        Ok(())
    };
    // Reuse only the transport. Every check revalidates the live identity,
    // policies and tool bindings and lets a failed or timed-out session drop.
    let mut session = Session::open(app, &mut sessions, &selected.slot).await?;
    let inv = inventory(&mut session.rpc, &session.thread)
        .await
        .context(UNAVAILABLE)?;
    ensure!(inv["account_key"] == selected.account, CHANGED);
    let row = inv["connections"]
        .as_array()
        .context(UNAVAILABLE)?
        .iter()
        .find(|r| r["app_id"] == selected.app_id && r["connector_key"] == selected.connector)
        .context(CHANGED)?;
    ensure!(
        links(row).is_some_and(|links| links.iter().any(|l| l.id(
            &selected.slot,
            &selected.account,
            &selected.app_id
        ) == id)),
        CHANGED
    );
    check()?;
    if !matches!(action, Action::Search(_)) {
        let profile = session
            .call(row, PROFILE, json!({"link_id":selected.link}))
            .await?;
        ensure!(
            profile["email"]
                .as_str()
                .is_some_and(|e| e.eq_ignore_ascii_case(&selected.email)),
            CHANGED
        );
    }
    let value = match action {
        Action::Profile => json!(selected.email),
        Action::Read(_, message) => {
            check()?;
            let data = session
                .call(
                    row,
                    READ,
                    json!({"link_id":selected.link,"message_id":message,"format":"full"}),
                )
                .await?;
            ensure!(
                data["id"] == message,
                "Gmail did not return the assigned message"
            );
            data
        }
        Action::Search(after) => {
            let mut args = json!({"link_id":selected.link,"label_ids":["INBOX"],"query":format!("after:{after}"),"max_results":100});
            let mut ids = Vec::new();
            let mut pages = HashSet::new();
            loop {
                let page = session.call(row, SEARCH, args.clone()).await?;
                let messages = page["message_ids"]
                    .as_array()
                    .context("Missing Gmail message IDs")?;
                ensure!(
                    messages.len() <= 100,
                    "Gmail exceeded the requested page size"
                );
                for item in messages {
                    let id = item
                        .as_str()
                        .filter(|s| {
                            !s.is_empty()
                                && s.len() <= 200
                                && s.bytes().all(|b| b.is_ascii_alphanumeric())
                        })
                        .context("Invalid Gmail message ID")?;
                    ids.push(id.to_owned());
                }
                if page["next_page_token"].is_null() {
                    break;
                }
                let next = page["next_page_token"]
                    .as_str()
                    .context("Invalid Gmail page token")?;
                ensure!(
                    !next.is_empty() && pages.insert(next.to_owned()) && pages.len() < 20,
                    "Gmail pagination could not finish. The previous check was preserved."
                );
                args["next_page_token"] = json!(next);
                check()?;
            }
            json!(ids)
        }
    };
    check()?;
    session.used = Instant::now();
    sessions.insert(selected.slot, session);
    Ok(value)
}

pub async fn profile(app: &App, bot: &str, id: &str) -> Result<String> {
    Ok(serde_json::from_value(
        request(app, bot, id, Action::Profile).await?,
    )?)
}

pub async fn read(app: &App, run: &Run, id: &str, message: &str) -> Result<Value> {
    request(app, &run.bot_id, id, Action::Read(run, message)).await
}

pub async fn changes(
    app: &App,
    w: &mut Watch,
    now: i64,
) -> Result<(String, BTreeMap<String, Value>)> {
    ensure!(
        w.input.mode == "fast",
        "Codex Gmail supports fast checks only"
    );
    let mut messages = BTreeMap::new();
    if w.history_id.is_empty() {
        w.mailbox = profile(app, &w.input.bot_id, &w.input.account_id).await?;
        if w.input.name == "Monitor Gmail inbox" {
            w.input.name = format!("Monitor {} inbox", w.mailbox);
        }
        // Profile verification may have needed retries. No search has run yet.
        return Ok((w.since.to_string(), messages));
    }
    // The connector has no history API. Store the last complete search's start
    // time in the cursor and overlap searches to tolerate indexing delays.
    let previous = w
        .history_id
        .parse::<i64>()
        .context("Invalid Codex Gmail search cursor")?;
    let after = w.since.max(previous.saturating_sub(60));
    let ids: Vec<String> = serde_json::from_value(
        request(
            app,
            &w.input.bot_id,
            &w.input.account_id,
            Action::Search(after),
        )
        .await?,
    )?;
    for id in ids {
        messages.insert(
            id.clone(),
            json!({"message_id":id,"account_id":w.input.account_id,"mailbox":w.mailbox}),
        );
    }
    Ok((now.to_string(), messages))
}
