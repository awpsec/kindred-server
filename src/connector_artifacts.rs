//! Connector-native chat records. Reviewed inputs remain separate from execution receipts.
use crate::{
    db::{self, Bot, Db, Run},
    runtime::{self, App, Shared},
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json,
    extract::{Path, State},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};

pub fn migrate(c: &Connection) -> Result<()> {
    c.execute_batch("CREATE TABLE IF NOT EXISTS connector_artifacts(id TEXT PRIMARY KEY,run_id TEXT NOT NULL REFERENCES runs(id),chat_id TEXT NOT NULL REFERENCES chats(id),bot_id TEXT NOT NULL REFERENCES bots(id),body TEXT NOT NULL,revision INTEGER NOT NULL DEFAULT 1,status TEXT NOT NULL,approval_id TEXT NOT NULL DEFAULT '',created INTEGER NOT NULL);
        CREATE INDEX IF NOT EXISTS connector_artifacts_run ON connector_artifacts(run_id);
        CREATE TABLE IF NOT EXISTS connector_action_grants(bot_id TEXT NOT NULL,origin TEXT NOT NULL,account_key TEXT NOT NULL,connector_key TEXT NOT NULL,action TEXT NOT NULL,permission TEXT NOT NULL,PRIMARY KEY(bot_id,origin,account_key,connector_key,action));
        UPDATE connector_artifacts SET status='interrupted' WHERE status IN ('preparing','pending','approved','ready','executing');")?;
    let columns=c.prepare("PRAGMA table_info(connector_artifacts)")?.query_map([],|r|r.get::<_,String>(1))?.collect::<rusqlite::Result<Vec<_>>>()?;
    if !columns.iter().any(|v|v=="progress_message_seq") { c.execute_batch("ALTER TABLE connector_artifacts ADD COLUMN progress_message_seq INTEGER NOT NULL DEFAULT 0;")?; }
    Ok(())
}
fn str_at<'a>(v: &'a Value, keys: &[&str]) -> &'a str {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .unwrap_or("")
}
pub fn service(args: &Value) -> String {
    crate::connector_records::service(str_at(args, &["toolkit", "connection"]), tool_name(args))
}
pub fn tool_name(args: &Value) -> &str {
    str_at(args, &["tool_slug", "tool_name"])
}
pub fn input(args: &Value) -> &Value {
    if args.get("input").is_some() {
        &args["input"]
    } else {
        &args["arguments"]
    }
}
pub fn input_key(args: &Value) -> &'static str {
    if args.get("input").is_some() {
        "input"
    } else {
        "arguments"
    }
}
pub fn email_send(args: &Value) -> bool {
    let tool = tool_name(args)
        .split("__")
        .last()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .replace('_', "");
    matches!(
        service(args).as_str(),
        "gmail" | "outlook" | "microsoftoutlook"
    ) && matches!(
        tool.as_str(),
        "send" | "reply" | "replyall" | "forward" | "forwardemail" | "forwardemails" | "forwardmessage"
            | "gmailreply" | "gmailforward" | "outlookreply" | "outlookforward"
            | "sendemail"
            | "sendmessage"
            | "senddraft"
            | "replytoemail"
            | "replyemail"
            | "gmailsendemail"
            | "gmailsendmessage"
            | "gmailsenddraft"
            | "gmailreplytoemail"
            | "outlooksendemail"
            | "outlooksendmessage"
            | "outlookreplytoemail"
            | "microsoftoutlooksendemail"
            | "sendmail"
            | "outlooksendmail"
            | "microsoftoutlooksendmail"
    )
}
/// Conservative review guard: drafting language must not inherit a standing send
/// grant. False positives ask for review; never infer permission from prose.
pub fn email_review_requested(prompt: &str) -> bool {
    prompt.split(|c: char| !c.is_alphabetic()).any(|word| {
        matches!(word.to_ascii_lowercase().as_str(),
            "draft" | "drafts" | "drafted" | "drafting" | "review" | "approve" |
            "approval" | "compose" | "prepare" | "write" | "propose" | "preview")
    })
}
pub fn read_only_hint(args: &Value) -> bool {
    let tool = tool_name(args)
        .split("__")
        .last()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    // Presentation only: this hint never grants permission to execute a Claude tool.
    ["get", "list", "search", "fetch", "read", "query", "find"]
        .iter()
        .any(|p| tool.starts_with(p))
}
fn field_value(value: &Value) -> Option<String> {
    if let Some(s) = value.as_str() {
        return Some(s.to_owned());
    }
    value
        .as_array()
        .filter(|a| a.iter().all(Value::is_string))
        .map(|a| {
            a.iter()
                .map(|s| s.as_str().unwrap())
                .collect::<Vec<_>>()
                .join(", ")
        })
}
pub fn email_fields(value: &Value) -> Value {
    if value["message"].is_object() {
        return crate::connector_edits::extend_email_fields(value, json!({}));
    }
    let mut fields = serde_json::Map::new();
    for (label, aliases) in [
        (
            "to",
            &[
                "to",
                "recipient_email",
                "recipient",
                "recipients",
                "to_addresses",
            ][..],
        ),
        ("cc", &["cc", "cc_addresses"][..]),
        ("bcc", &["bcc", "bcc_addresses"][..]),
        (
            "from",
            &["from", "sender", "sender_email", "from_email"][..],
        ),
        ("subject", &["subject", "subject_line"][..]),
        (
            "body",
            crate::connector_edits::EMAIL_BODY_KEYS,
        ),
    ] {
        if let Some((key, text)) = aliases
            .iter()
            .find_map(|k| value.get(*k).and_then(field_value).map(|s| (*k, s)))
        {
            fields.insert(label.into(), json!({"key":key,"text":text,"array":value[key].is_array(),"editable":label!="from" && !crate::connector_edits::opaque_email(value),"format":if label=="body" && crate::connector_edits::html_body(value,key){"html"}else{"text"}}));
        }
    }
    crate::connector_edits::extend_email_fields(value, json!(fields))
}
fn kind(args: &Value) -> &'static str {
    crate::connector_records::family(&service(args))
}
fn title(args: &Value) -> String {
    let value = input(args);
    if let Some(subject) = value["message"]["subject"]
        .as_str()
        .filter(|s| !s.is_empty())
    {
        return runtime::bounded(subject, 300).to_owned();
    }
    let subject = str_at(
        value,
        &[
            "subject",
            "subject_line",
            "title",
            "name",
            "summary",
            "item_name",
        ],
    );
    if !subject.is_empty() {
        return runtime::bounded(subject, 300).to_owned();
    }
    tool_name(args)
        .split("__")
        .last()
        .unwrap_or("Connector activity")
        .replace('_', " ")
}
pub fn record(c: &Connection, id: &str) -> Result<Value> {
    let (body, run, chat, bot, revision, status, approval, created): (String,String,String,String,i64,String,String,i64) = c.query_row(
        "SELECT body,run_id,chat_id,bot_id,revision,status,approval_id,created FROM connector_artifacts WHERE id=?", [id],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?,r.get(7)?))).context("Connector card not found")?;
    let mut value: Value = serde_json::from_str(&body)?;
    for (k, v) in [
        ("id", json!(id)),
        ("run_id", json!(run)),
        ("chat_id", json!(chat)),
        ("bot_id", json!(bot)),
        ("revision", json!(revision)),
        ("status", json!(status)),
        ("approval_id", json!(approval)),
        ("created", json!(created)),
    ] {
        value[k] = v;
    }
    // Authoritative persisted anchor; never trust connector inputs for ownership.
    value["progress_message_seq"]=json!(c.query_row("SELECT progress_message_seq FROM connector_artifacts WHERE id=?",[id],|r|r.get::<_,i64>(0))?);
    // Correct historical receipts made before reply/forward were recognized as
    // sends, without executing or changing the recorded action.
    value["email_send"] = json!(email_send(&json!({"toolkit":value["connector"],"tool_name":value["tool"]})));
    value["email"] = email_fields(&value["input"]);
    value.as_object_mut().unwrap().remove("remote_draft_preview");
    if value["email_send"] == true && crate::email_draft_preview::reference(&value["input"]).is_some() {
        let mut args=value["review_scope"].clone();
        if !args.is_object() {
            let raw:Option<String>=c.query_row("SELECT args FROM approvals WHERE id=?",[value["approval_id"].as_str().unwrap_or("")],|r|r.get(0)).optional()?;
            args=raw.and_then(|s|serde_json::from_str(&s).ok()).unwrap_or(Value::Null);
        }
        if args.is_object() {
            args["input"]=value["input"].clone();
            args["remote_precondition"]=value["remote_precondition"].clone();
            let current=crate::email_draft_preview::resolve(c,value["run_id"].as_str().unwrap_or(""),&args)?.map(|p|crate::email_draft_preview::contract(&p,&args));
            if let Some(frozen)=value.get("draft_contract").cloned().or_else(||current.clone()) {
                let unchanged=current.as_ref().is_some_and(|c|c["digest"]==frozen["digest"]);
                value["email"]=frozen["content"]["email"].clone();
                value["review_digest"]=frozen["digest"].clone();
                value["draft_contract_changed"]=json!(!unchanged);
                value["remote_draft_preview"]=json!(unchanged);
            }
        }
    }
    if value["kind"] == "email" && crate::email_outbox::outgoing(&json!({
        "toolkit":value["connector"], "tool_name":value["tool"], "read_only":value["read_only"]
    })) {
        crate::email_outbox::describe(&mut value);
    }
    value["body_resave_required"] = json!(value["kind"] == "email" && crate::connector_edits::validate_email_delivery(&value).is_err());
    value["review_requested"]=json!(c.query_row("SELECT EXISTS(SELECT 1 FROM chat_send_receipts WHERE request_id=?)",[id],|r|r.get::<_,bool>(0))?);
    if crate::connector_edits::read_only(&value) {
        if let Some(fields) = value["email"].as_object_mut() {
            for field in fields.values_mut().filter(|v| v.is_object()) {
                field["editable"] = json!(false);
            }
        }
    }
    value["edit_fields"] = crate::connector_edits::fields(&value);
    value["preview_records"] = json!(crate::connector_records::extract(
        value["connector"].as_str().unwrap_or(""),
        &value["input"]
    ));
    Ok(value)
}
/// Older monitor turns sent through a provider or connected app. Only a
/// completed Slack post counts, never a read, draft, pending or failed send.
pub(crate) fn slack_message_sent(c: &Connection, run: &str) -> Result<bool> {
    let mut q = c.prepare(
        "SELECT json_extract(body,'$.tool') FROM connector_artifacts
         WHERE (run_id=?1 OR run_id IN (SELECT run_id FROM routine_execution
             WHERE root_run_id=(SELECT root_run_id FROM routine_execution WHERE run_id=?1)))
           AND status='completed' AND json_extract(body,'$.connector')='slack'
           AND COALESCE(json_extract(body,'$.read_only'),0)=0",
    )?;
    for tool in q.query_map([run], |r| r.get::<_, Option<String>>(0))? {
        let Some(tool) = tool? else { continue };
        let action = tool.rsplit("__").next().unwrap_or("").to_ascii_lowercase();
        if matches!(
            action.strip_prefix("slack.").unwrap_or(&action).replace(['_', '.'], "").as_str(),
            "sendmessage" | "slacksendmessage" | "postmessage" | "slackpostmessage"
                | "chatpostmessage" | "slackchatpostmessage"
        ) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub fn create(db: &Db, run: &Run, args: &Value) -> Result<String> {
    ensure!(input(args).is_object(), "Invalid connector inputs");
    ensure!(
        input(args).to_string().len() <= 200_000,
        "Connector input too large for review"
    );
    let id = db::id();
    let mut body = json!({"remote_precondition":args["remote_precondition"],"review_scope":{"origin":args["origin"],"account_key":args["account_key"],"connector_key":args["connector_key"]},"connector":service(args),"connection":str_at(args,&["connection","toolkit"]),"source":match args["origin"].as_str(){Some("claude-account")=>"Claude",Some("codex-account")=>"Codex",_=>"Kindred"},"tool":tool_name(args),"kind":kind(args),"title":title(args),"email_send":email_send(args),"retry_unknown":run.prompt.starts_with("Prepare a NEW email revision for my review.") && run.prompt.contains("This may already have been sent"),"account":str_at(args,&["account_name","account_id"]),"original_input":input(args),"input":input(args),"records":[],"forced":args["forced"]==true,"read_only":args["read_only"]==true,"display_read_only":args["read_only"]==true || (args["origin"]=="claude-account" && read_only_hint(args))});
    let outgoing = crate::email_outbox::outgoing(args);
    if outgoing {
        // A follow-up can explicitly request an image during this same run.
        let mut instructions = run.prompt.clone();
        for follow_up in db.steered_texts(&run.id)? {
            instructions.push('\n');
            instructions.push_str(&follow_up);
        }
        crate::email_outbox::prepare(&mut body, &instructions);
    }
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction()?;
    if outgoing {
        crate::email_outbox::capture_hints(&tx, &run.id, &mut body)?;
    }
    crate::progress_updates::qualify(&tx,&run.id,"Use connected service")?;
    let progress_message_seq:i64=tx.query_row("SELECT CASE WHEN mode='summaries' AND phase='commentary' AND COALESCE(work_qualified,1)=1 THEN message_seq ELSE 0 END FROM message_progress WHERE run_id=? ORDER BY message_seq DESC LIMIT 1",[&run.id],|r|r.get(0)).optional()?.unwrap_or(0);
    tx.execute("INSERT INTO connector_artifacts(id,run_id,chat_id,bot_id,body,status,created,progress_message_seq) VALUES(?,?,?,?,?,'preparing',?,?)",params![id,run.id,run.chat_id,run.bot_id,body.to_string(),db::now(),progress_message_seq])?;
    // Monitor activity stays in the audit trail. request_approval inserts
    // its own visible card if this operation actually needs an owner decision.
    if crate::routine_completion::monitor_origin(&tx, &run.id)?.is_none() {
        // A send of a remote draft the bot has not read yet is bounced back to
        // the bot by review(); keep that placeholder out of the chat so only the
        // card for the loaded draft appears.
        let unread=body["email_send"]==true && crate::email_draft_preview::reference(input(args)).is_some() && record(&tx,&id)?["remote_draft_preview"]!=true;
        tx.execute("INSERT INTO chat_messages(chat_id,sender,body,kind,run_id,created,suppressed) VALUES(?,?,?,'connector_artifact',?,?,?)",params![run.chat_id,run.bot_id,id,run.id,db::now(),unread||crate::initiative::is_run(&tx,&run.id)?])?;
    }
    tx.commit()?;
    Ok(id)
}
pub async fn review(
    app: &App,
    bot: &Bot,
    run: &Run,
    tool: &str,
    args: &mut Value,
    force: bool,
) -> Result<bool> {
    let id = args["artifact_id"]
        .as_str()
        .context("Connector card missing")?
        .to_owned();
    let route = crate::connector_policy::guard_monitor_write(&app.db.0.lock().unwrap(), &run.id, args);
    if let Err(error) = route {
        set_status(&app.db, &id, "denied")?;
        return Err(error);
    }
    let mut force = force;
    if crate::email_outbox::outgoing(args) {
        let card=record(&app.db.0.lock().unwrap(),&id)?;
        if card["email_prepared"] == true {
            // Approval, editable card and provider all receive the same prepared payload.
            let key = input_key(args);
            args[key] = card["input"].clone();
        }
        force |= crate::email_outbox::requires_review(&card);
        if email_send(args) && crate::email_draft_preview::reference(input(args)).is_some() && card["remote_draft_preview"] != true {
            let message="Load this remote draft with the same connection's full draft-read tool, then request sending it again. Kindred needs its recipients and complete body for review; do not repeat this send before reading it. Nothing was sent.";
            complete(&app.db,&id,&json!({"text":message,"failed":true}),true)?;
            anyhow::bail!(message);
        }
    }
    let allowed = match runtime::approve_required(app, bot, run, tool, args, force).await {
        Ok(allowed) => allowed,
        Err(error) => {
            if crate::initiative::is_run(&app.db.0.lock().unwrap(), &run.id)? {
                // A background check reports the proposed next step; it never
                // leaves a connector card spinning for an approval it cannot request.
                complete(&app.db, &id, &json!({"text":error.to_string(),"failed":true}), true)?;
            }
            return Err(error);
        }
    };
    let value = record(&app.db.0.lock().unwrap(), &id)?;
    if !allowed {
        let feedback = value["feedback"].as_str().unwrap_or("");
        if !feedback.is_empty() {
            anyhow::bail!(
                "The user requested changes before this action. Nothing was sent by this call. Feedback: {feedback}. Prepare a revised action for review; do not repeat the unchanged action."
            );
        }
        set_status(&app.db, &id, "denied")?;
        return Ok(false);
    }
    let key = input_key(args);
    args[key] = value["input"].clone();
    set_status(&app.db, &id, "ready")?;
    Ok(true)
}
pub fn set_status(db: &Db, id: &str, status: &str) -> Result<()> {
    db.0.lock().unwrap().execute(
        "UPDATE connector_artifacts SET status=? WHERE id=?",
        params![status, id],
    )?;
    Ok(())
}
// Claim the exact reviewed call once. A changed permission can stop an automatic
// dispatch, but cannot erase the person's explicit approval for this one call.
pub fn dispatch(db: &Db, run: &Run, args: &Value) -> Result<()> {
    let id = args["artifact_id"]
        .as_str()
        .context("Connector card missing")?;
    let c = db.0.lock().unwrap();
    crate::connector_policy::guard_monitor_write(&c, &run.id, args)?;
    let initiative = crate::initiative::is_run(&c, &run.id)?;
    if initiative {
        ensure!(crate::initiative::active(&c, &run.id)?, "Initiative was turned off or stopped, or its commitment or source changed. This action was not executed.");
        ensure!(crate::initiative::remaining_seconds(&c, &run.id, db::now())?.is_none_or(|seconds| seconds > 0),
            "This initiative check reached its 15-minute budget. This action was not executed.");
    }
    let card = record(&c, id)?;
    crate::connector_edits::validate_email_delivery(&card)?;
    ensure!(input(args) == &card["input"], "Connector inputs changed after review");
    let explicit: bool = c.query_row("SELECT EXISTS(SELECT 1 FROM connector_artifacts f JOIN approvals a ON a.id=f.approval_id WHERE f.id=? AND a.status='approved')",[id],|r|r.get(0))?;
    ensure!(explicit || !crate::email_outbox::requires_review(&card), "Review this email's attachments and links before sending. Nothing was sent.");
    if !explicit && (initiative || args["read_only"] != true || args["origin"] == "codex-account") {
        ensure!(
            crate::connector_policy::approval_override_locked(&c, &run.bot_id, args)?
                .unwrap_or(true),
            "Connector permission changed before dispatch. Review this action again."
        );
    }
    let changed = c.execute("UPDATE connector_artifacts SET status='executing' WHERE id=? AND run_id=? AND status='ready' AND EXISTS(SELECT 1 FROM runs WHERE id=? AND status='running')",params![id,run.id,run.id])?;
    ensure!(
        changed == 1,
        "This connector action is no longer ready to execute"
    );
    Ok(())
}
fn text(value: &Value) -> String {
    if let Some(s) = value.as_str() {
        runtime::bounded(s, 16000).to_owned()
    } else if value.is_number() || value.is_boolean() {
        value.to_string()
    } else {
        String::new()
    }
}
fn received_email(value: &Value) -> Option<Value> {
    let mut email = serde_json::Map::new();
    if let Some(headers) = value["payload"]["headers"].as_array() {
        for header in headers {
            let name = header["name"].as_str().unwrap_or("").to_ascii_lowercase();
            if matches!(name.as_str(), "subject" | "from" | "to" | "cc" | "bcc") {
                if let Some(v) = header["value"].as_str() {
                    email.insert(name, json!(runtime::bounded(v, 8000)));
                }
            }
        }
        fn body(part: &Value, depth: usize) -> Option<(String, bool)> {
            use base64::Engine;
            if depth > 5 {
                return None;
            }
            let mime = part["mimeType"].as_str().unwrap_or("");
            if part["filename"].as_str().is_some_and(|name| !name.is_empty()) {
                return None;
            }
            if matches!(mime, "text/plain" | "text/html") {
                if let Some(data) = part["body"]["data"].as_str() {
                    if data.len() < 200_000 {
                        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .decode(data.trim_end_matches('='))
                            .ok()?;
                        let text = String::from_utf8(bytes).ok()?;
                        return Some((
                            runtime::bounded(&text, 16000).to_owned(),
                            mime == "text/html",
                        ));
                    }
                }
            }
            let parts = part["parts"].as_array()?;
            for part in parts
                .iter()
                .filter(|p| p["mimeType"] == "text/plain")
                .chain(parts.iter().filter(|p| p["mimeType"] != "text/plain"))
            {
                if let Some(v) = body(part, depth + 1) {
                    return Some(v);
                }
            }
            None
        }
        if let Some((text, html)) = body(&value["payload"], 0) {
            email.insert(if html { "body_html" } else { "body" }.into(), json!(text));
        }
    } else if value.get("subject").is_some()
        && (value.get("from").is_some()
            || value.get("sender").is_some()
            || value.get("to").is_some()
            || value.get("toRecipients").is_some())
    {
        fn address(v: &Value) -> String {
            if let Some(a) = v.as_array() {
                return a
                    .iter()
                    .map(address)
                    .filter(|v| !v.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ");
            }
            if let Some(s) = v.as_str() {
                return s.to_owned();
            }
            let e = v.get("emailAddress").unwrap_or(v);
            let a = str_at(e, &["address", "email"]);
            let n = str_at(e, &["name"]);
            if !a.is_empty() && !n.is_empty() {
                format!("{n} <{a}>")
            } else {
                a.into()
            }
        }
        for (label, keys) in [
            ("subject", &["subject"][..]),
            ("from", &["from", "sender"][..]),
            ("to", &["to", "toRecipients"][..]),
            ("cc", &["cc", "ccRecipients"][..]),
            ("bcc", &["bcc", "bccRecipients"][..]),
        ] {
            if let Some(v) = keys.iter().find_map(|k| value.get(*k)) {
                let text = if label == "subject" {
                    text(v)
                } else {
                    address(v)
                };
                if !text.is_empty() {
                    email.insert(label.into(), json!(text));
                }
            }
        }
        if let Some(body) = value.get("body") {
            if body.is_string() {
                email.insert("body".into(), json!(text(body)));
            } else if let Some(content) = body["content"].as_str() {
                email.insert(
                    if body["contentType"]
                        .as_str()
                        .unwrap_or("")
                        .eq_ignore_ascii_case("html")
                    {
                        "body_html"
                    } else {
                        "body"
                    }
                    .into(),
                    json!(runtime::bounded(content, 16000)),
                );
            }
        }
        if !email.contains_key("body") && !email.contains_key("body_html") {
            for key in ["plaintextBody", "body_text", "textBody", "htmlBody", "body_html", "html_body"] {
                if let Some(body) = value[key].as_str() {
                    email.insert(if key.to_ascii_lowercase().contains("html") { "body_html" } else { "body" }.into(),json!(runtime::bounded(body,16000)));
                    break;
                }
            }
        }
        if !email.contains_key("body") && !email.contains_key("body_html") {
            if let Some(snippet) = value.get("snippet").or_else(|| value.get("bodyPreview")) {
                email.insert("body".into(), json!(text(snippet)));
            }
        }
    }
    if email.is_empty() {
        None
    } else {
        Some(json!(email))
    }
}
fn extract(value: &Value, out: &mut Vec<Value>, depth: usize) {
    if depth > 8 || out.len() >= 30 {
        return;
    }
    if let Some(s) = value.as_str() {
        if s.len() <= 200_000 {
            if let Ok(v) = serde_json::from_str::<Value>(s) {
                extract(&v, out, depth + 1);
            }
        }
        return;
    }
    if let Some(items) = value.as_array() {
        for item in items.iter().take(30) {
            extract(item, out, depth + 1);
        }
        return;
    }
    let Some(map) = value.as_object() else {
        return;
    };
    if let Some(email) = received_email(value) {
        let mut fields = email_fields(&email);
        let attachments = crate::email_draft_preview::attachments(value);
        if !attachments.is_empty() {
            fields["attachments"] = json!(attachments);
        } else if value["hasAttachments"] == true || value["has_attachments"] == true {
            fields["has_attachments"] = json!(true);
        }
        out.push(json!({"title":email["subject"].as_str().unwrap_or("Email without a subject"),"email":fields,"fields":{"id":value["id"]},"lines":[]}));
        return;
    }
    let nested = value
        .get("fields")
        .filter(|v| v.is_object())
        .unwrap_or(value);
    let heading = str_at(value, &["subject", "title", "name", "Summary", "DocNumber"]);
    let heading = if heading.is_empty() {
        str_at(nested, &["summary", "title", "name"])
    } else {
        heading
    };
    if !heading.is_empty() {
        let mut fields = serde_json::Map::new();
        for k in [
            "id",
            "key",
            "status",
            "state",
            "assignee",
            "due_date",
            "dueDate",
            "DueDate",
            "DocNumber",
            "TotalAmt",
            "Balance",
            "CurrencyRef",
            "CustomerRef",
            "customer",
            "board",
            "board_id",
            "url",
            "webUrl",
            "web_url",
            "description",
            "snippet",
            "body",
            "content",
            "from",
            "to",
            "subject",
        ] {
            let v = value.get(k).or_else(|| nested.get(k));
            if let Some(v) = v {
                let s = if v.is_object() {
                    str_at(v, &["name", "displayName", "value", "text"]).to_owned()
                } else {
                    text(v)
                };
                if !s.is_empty() {
                    fields.insert(k.into(), json!(s));
                }
            }
        }
        if let Some(columns) = value["column_values"].as_array() {
            for col in columns.iter().take(12) {
                let key = str_at(col, &["title", "id"]);
                let val = str_at(col, &["text"]);
                if !key.is_empty() && !val.is_empty() {
                    fields.insert(key.into(), json!(runtime::bounded(val, 1000)));
                }
            }
        }
        let lines=value["Line"].as_array().into_iter().flatten().take(30).filter_map(|line| {
            let detail=&line["SalesItemLineDetail"];if line["DetailType"]!="SalesItemLineDetail"{return None;}
            Some(json!({"description":str_at(line,&["Description"]),"quantity":detail["Qty"],"rate":detail["UnitPrice"],"amount":line["Amount"]}))
        }).collect::<Vec<_>>();
        out.push(json!({"title":runtime::bounded(heading,300),"fields":fields,"lines":lines}));
    }
    for key in [
        "data",
        "value",
        "results",
        "items",
        "issues",
        "nodes",
        "edges",
        "node",
        "pages",
        "messages",
        "emails",
        "Invoice",
        "QueryResponse",
        "invoices",
        "content",
        "text",
        "body",
        "storage",
    ] {
        if let Some(v) = map.get(key) {
            extract(v, out, depth + 1);
        }
    }
}
pub fn complete(db: &Db, id: &str, result: &Value, failed: bool) -> Result<()> {
    let mut c = db.0.lock().unwrap();
    let tx = c.transaction()?;
    let mut value = record(&tx, id)?;
    crate::email_draft_preview::save_result(&tx,&value,result,failed)?;
    let mut records = Vec::new();
    if !failed {
        records =
            crate::connector_records::extract(value["connector"].as_str().unwrap_or(""), result);
        if records.is_empty() {
            extract(result, &mut records, 0);
        }
    }
    let run = value["run_id"].as_str().context("Missing connector run")?;
    if crate::routine_completion::monitor_origin(&tx, run)?.is_none() {
        // Also publish receipts for calls created by an older server before upgrade.
        tx.execute("INSERT INTO chat_messages(chat_id,sender,body,kind,run_id,created) SELECT ?,?,?,'connector_artifact',?,? WHERE NOT EXISTS(SELECT 1 FROM chat_messages WHERE kind='connector_artifact' AND body=?)",params![value["chat_id"].as_str(),value["bot_id"].as_str(),id,value["run_id"].as_str(),value["created"].as_i64().unwrap_or_else(db::now),id])?;
    }
    if crate::initiative::is_run(&tx, value["run_id"].as_str().unwrap_or(""))? {
        tx.execute("UPDATE chat_messages SET suppressed=1 WHERE kind='connector_artifact' AND body=?",[id])?;
    }
    if value["email_send"]==true {
        value["delivery_state"]=json!(if failed {if value["status"]=="executing" {"unknown"} else {"not_sent"}} else {"sent"});
        value["completed_at"]=json!(db::now());
    }
    value["records"] = json!(records);
    value["outcome"] = json!(if failed {
        "The connector returned an error. Verify external state before retrying a change."
    } else {
        "The connector returned successfully."
    });
    tx.execute("UPDATE connector_artifacts SET body=?,status=?,revision=revision+1 WHERE id=? AND status NOT IN ('denied','changes_requested','cancelled')",params![value.to_string(),if failed{"failed"}else{"completed"},id])?;
    tx.commit()?;
    Ok(())
}
#[cfg(test)]
fn apply_email_edit(current: &Value, edits: &Value) -> Result<Value> {
    crate::connector_edits::apply(&json!({"kind":"email","input":current}), edits)
}
pub async fn action(
    State(app): State<Shared>,
    Path(id): Path<String>,
    Json(v): Json<Value>,
) -> Result<Json<Value>, crate::web::Error> {
    Ok(Json(update(&app, &id, &v)?))
}
pub fn update(app: &App, id: &str, v: &Value) -> Result<Value> {
    let revision = v["revision"]
        .as_i64()
        .context("Review the current card before changing it")?;
    let action = v["action"].as_str().unwrap_or("");
    if action=="review_again" {
        let card=record(&app.db.0.lock().unwrap(),id)?;
        ensure!(card["revision"]==revision,"This draft changed. Review the current version.");
        ensure!(card["email_send"]==true && matches!(card["status"].as_str(),Some("failed"|"interrupted")),"Only an unsuccessful email can be reviewed again");
        let unknown=card["delivery_state"]!="not_sent";
        ensure!(!unknown||v["confirm_unknown"]==true,"This may already have been sent. Check your Sent folder before requesting another review.");
        // One new review task per terminal revision, stable across clients and
        // lost responses. The source card UUID owns this send receipt.
        let request=id;
        let next=if v["fields"].as_object().is_some_and(|o|!o.is_empty()){crate::connector_edits::apply(&card,&v["fields"])?}else{card["input"].clone()};
        let prompt=format!("Prepare a NEW email revision for my review. Do not send it without my new explicit approval. The earlier call is terminal and must not be replayed. {} Source card {} revision {}, connection {}, tool {}. Use these saved draft inputs, preserving recipients and intentional attachments. Leave out unused inline images from earlier signatures and check links against the intended addresses: {}",if unknown{"This may already have been sent; I checked the Sent folder and requested a fresh review."}else{"The earlier call did not dispatch."},id,revision,card["connection"].as_str().unwrap_or(""),card["tool"].as_str().unwrap_or(""),next);
        ensure!(prompt.len()<=64000,"This email is too large to request another review here. Ask your bot to prepare a new draft.");
        let runs=app.db.chat_send_request_mode(card["chat_id"].as_str().unwrap_or(""),&prompt,&[card["bot_id"].as_str().unwrap_or("").into()],&[],None,Some(request),"queue")?;
        return Ok(json!({"review_requested":true,"run_ids":runs,"source_artifact_id":id,"source_revision":revision,"delivery_unknown":unknown}));
    }
    if matches!(action, "edit" | "remove_attachments" | "remove_selected_attachments") {
        let mut c = app.db.0.lock().unwrap();
        let tx = c.transaction()?;
        let mut card = record(&tx, &id)?;
        ensure!(
            card["revision"] == revision && card["status"] == "pending",
            "This draft changed or is no longer waiting. Reload the current version."
        );
        let next = if action == "edit" {
            crate::connector_edits::apply(&card, &v["fields"])?
        } else {
            crate::email_outbox::edit_files(&card, v)?
        };
        let approval = card["approval_id"].as_str().unwrap_or("").to_owned();
        let raw:String=tx.query_row("SELECT args FROM approvals WHERE id=? AND status='pending' AND run_id IN(SELECT id FROM runs WHERE status='awaiting_approval')",[&approval],|r|r.get(0)).context("This approval has ended")?;
        let mut args: Value = serde_json::from_str(&raw)?;
        let key = input_key(&args);
        args[key] = next.clone();
        card["title"] = json!(title(&args));
        if card["kind"] == "email" { crate::email_contacts::remember(&tx, &next)?; }
        card["input"] = next;
        card["edited_by_user"] = json!(true);
        tx.execute(
            "UPDATE approvals SET args=? WHERE id=?",
            params![args.to_string(), approval],
        )?;
        tx.execute(
            "UPDATE connector_artifacts SET body=?,revision=revision+1 WHERE id=?",
            params![card.to_string(), id],
        )?;
        tx.execute(
            "INSERT INTO events(run_id,kind,body,created) VALUES(?,'connector_draft_edited',?,?)",
            params![
                card["run_id"].as_str(),
                json!({"artifact_id":id,"revision":revision+1,"fields":v["fields"]}).to_string(),
                db::now()
            ],
        )?;
        tx.commit()?;
    } else {
        ensure!(
            matches!(action, "approve" | "deny" | "changes"),
            "Unsupported connector card action"
        );
        let card = record(&app.db.0.lock().unwrap(), &id)?;
        if action == "approve" && card["review_digest"].is_string() {
            ensure!(v["review_digest"] == card["review_digest"], "This draft changed. Review the current card before approving.");
        }
        let feedback = if action == "changes" {
            Some(
                v["feedback"]
                    .as_str()
                    .context("Describe the requested changes")?,
            )
        } else {
            None
        };
        crate::connector_policy::decide_checked(
            &app.db,
            card["approval_id"].as_str().unwrap_or(""),
            action == "approve",
            v["choice"].as_str().unwrap_or(""),
            Some(revision),
            feedback,
        )?;
    }
    record(&app.db.0.lock().unwrap(), id)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (Shared, Bot, Run, Value, String) {
        fixture_in_chat(false)
    }
    fn fixture_in_chat(group: bool) -> (Shared, Bot, Run, Value, String) {
        let app = crate::tests::app();
        let bot = crate::tests::bot(&app.db, "claude-code");
        crate::connector_policy::catalogue(&app.db,&"a".repeat(64),&json!([{"origin":"claude-account","name":"claude.ai Gmail","display_name":"Gmail","connector_key":"gmail-1","status":"connected","tools":["mcp__claude_ai_Gmail__send_email"]}])).unwrap();
        let run = if group {
            let helper = crate::tests::bot(&app.db, "claude-code");
            let chat = crate::chats::Chat {
                id: crate::db::id(), name: "Review team".into(),
                description: "Review drafts before sending.".into(),
                members: vec![bot.id.clone(), helper.id.clone()],
                bot_only: false, archived: false, pinned: false, last_message: None,
            };
            app.db.save_chat(&chat).unwrap();
            app.db.chat_send(&chat.id, "Send the reviewed email", &[bot.id.clone()]).unwrap();
            app.db.claim_bot(&bot.id).unwrap().unwrap()
        } else {
            let id = app.db.queue(&bot.id, "Send the reviewed email", 0).unwrap();
            app.db.claim().unwrap();
            app.db.run(&id).unwrap()
        };
        let mut args = json!({"origin":"claude-account","account_key":"a".repeat(64),"connector_key":"gmail-1","connection":"claude.ai Gmail","tool_name":"mcp__claude_ai_Gmail__send_email","input":{"to":["review@example.invalid"],"subject":"Review draft","body":"Original body","thread_id":"preserve-thread","attachments":[{"id":"preserve-attachment"}]}});
        let id = create(&app.db, &run, &args).unwrap();
        args["artifact_id"] = json!(id);
        (app, bot, run, args, id)
    }
    fn pending(app: &App, run: &Run, args: &Value) -> i64 {
        app.db
            .request_approval(&run.id, "claude_connector", args)
            .unwrap();
        record(
            &app.db.0.lock().unwrap(),
            args["artifact_id"].as_str().unwrap(),
        )
        .unwrap()["revision"]
            .as_i64()
            .unwrap()
    }
    #[tokio::test]
    async fn remote_draft_receipt_review_preserves_exact_dispatch_and_legacy_pending_cards() {
        for origin in ["claude-account","codex-account","kindred"] {
            let (app,_,run,mut args,_)=fixture();args["origin"]=json!(origin);
            let body=if origin=="codex-account" { r#"{"literal":"JSON belongs in this email"}"# } else {"Exact complete draft body"};
            let mut read=args.clone();read["tool_name"]=json!("get_draft");read["input"]=json!({"draftId":"draft-fixture"});
            let read_id=create(&app.db,&run,&read).unwrap();
            complete(&app.db,&read_id,&json!({"content":[{"type":"text","text":json!({"id":"draft-fixture","toRecipients":["review@example.invalid"],"plaintextBody":body,"subject":"Reviewed remotely","attachments":[{"filename":"report.docx","content":"DO_NOT_RETAIN"}]}).to_string()}]}),false).unwrap();
            let evidence:String=app.db.0.lock().unwrap().query_row("SELECT body FROM events WHERE kind='connector_preview_result' AND run_id=? ORDER BY seq DESC LIMIT 1",[&run.id],|r|r.get(0)).unwrap();assert!(!evidence.contains("DO_NOT_RETAIN"));
            args["input"]=json!({"draftId":"draft-fixture"});let id=create(&app.db,&run,&args).unwrap();args["artifact_id"]=json!(id);
            let rev=pending(&app,&run,&args);
            // Old pending cards have no new provenance field; their persisted
            // approval still contains the authoritative account binding.
            app.db.0.lock().unwrap().execute("UPDATE connector_artifacts SET body=json_remove(body,'$.review_scope') WHERE id=?",[&id]).unwrap();
            let card=record(&app.db.0.lock().unwrap(),&id).unwrap();
            assert_eq!(card["email"]["body"]["text"],body);assert_eq!(card["email"]["body"]["editable"],false);assert_eq!(card["remote_draft_preview"],true);
            assert!(update(&app,&id,&json!({"action":"edit","revision":rev,"fields":{"body":"Not the remote draft"}})).is_err());
            update(&app,&id,&json!({"action":"approve","revision":rev,"review_digest":card["review_digest"]})).unwrap();
            app.db.finish(&run.id,"running","","").unwrap();set_status(&app.db,&id,"ready").unwrap();
            dispatch(&app.db,&run,&args).unwrap();assert!(dispatch(&app.db,&run,&args).is_err());
            assert_eq!(record(&app.db.0.lock().unwrap(),&id).unwrap()["input"],json!({"draftId":"draft-fixture"}));
        }
    }
    #[test]
    fn changed_remote_draft_cannot_replace_frozen_review_or_dispatch() {
        let (app,_,run,mut args,_) = fixture();
        args["input"] = json!({"draftId":"frozen-draft"});
        let save = |body: &str, version: &str| {
            let mut read=args.clone();read["tool_name"]=json!("get_draft");
            let id=create(&app.db,&run,&read).unwrap();
            complete(&app.db,&id,&json!({"id":"frozen-draft","to":["review@example.invalid"],"plaintextBody":body,"etag":version}),false).unwrap();
        };
        save("Original message","v1");
        let id=create(&app.db,&run,&args).unwrap();
        let mut send=args.clone();send["artifact_id"]=json!(id);
        let rev=pending(&app,&run,&send);
        let first=record(&app.db.0.lock().unwrap(),&id).unwrap();
        assert!(update(&app,&id,&json!({"action":"approve","revision":rev,"review_digest":"wrong"})).is_err());
        save("Changed message","v2");
        let changed=record(&app.db.0.lock().unwrap(),&id).unwrap();
        assert_eq!(changed["email"]["body"]["text"],"Original message");
        assert_eq!(changed["draft_contract_changed"],true);
        assert_eq!(changed["review_digest"],first["review_digest"]);
        assert!(update(&app,&id,&json!({"action":"approve","revision":rev,"review_digest":first["review_digest"]})).is_err());
        assert!(dispatch(&app.db,&run,&send).is_err());
        assert_eq!(app.db.approvals().unwrap().len(),1);
    }
    #[tokio::test]
    async fn incomplete_remote_draft_returns_to_bot_instead_of_unanswerable_approval() {
        let (app,bot,run,mut args,_)=fixture();args["input"]=json!({"draftId":"not-read"});
        let id=create(&app.db,&run,&args).unwrap();args["artifact_id"]=json!(id);
        let err=review(&app,&bot,&run,"claude_connector",&mut args,false).await.unwrap_err();
        assert!(err.to_string().contains("full draft-read"));assert!(app.db.approvals().unwrap().is_empty());
        assert_eq!(record(&app.db.0.lock().unwrap(),&id).unwrap()["status"],"failed");
        let shown=|id:&str|app.db.0.lock().unwrap().query_row("SELECT suppressed=0 FROM chat_messages WHERE kind='connector_artifact' AND body=?",[id],|r|r.get::<_,bool>(0)).unwrap();
        // The bounced placeholder never shows as an "Email preview unavailable" card.
        assert!(!shown(&id));
        assert!(dispatch(&app.db,&run,&args).is_err());
        // A stale serialized display flag must never authorize a missing read.
        app.db.0.lock().unwrap().execute("UPDATE connector_artifacts SET body=json_set(body,'$.remote_draft_preview',json('true')) WHERE id=?",[&id]).unwrap();
        assert_ne!(record(&app.db.0.lock().unwrap(),&id).unwrap()["remote_draft_preview"],true);

        // Once the draft is read, the retried send is the one card in the chat.
        let mut read=args.clone();read["tool_name"]=json!("get_draft");
        let read_id=create(&app.db,&run,&read).unwrap();
        complete(&app.db,&read_id,&json!({"id":"not-read","to":["review@example.invalid"],"plaintextBody":"Loaded body"}),false).unwrap();
        let retry=create(&app.db,&run,&args).unwrap();
        assert!(shown(&retry));assert_eq!(record(&app.db.0.lock().unwrap(),&retry).unwrap()["remote_draft_preview"],true);
    }
    #[test]
    fn push_cancels_email_review_without_allowing_send_or_losing_receipt() {
        let (app,_bot,run,args,id)=fixture();
        pending(&app,&run,&args);
        let source=app.db.chat_send(&run.chat_id,"Revise the draft first",&[]).unwrap()[0].clone();
        assert_eq!(app.db.push_queued(&run.chat_id,&[source]).unwrap()["requested_count"],1);
        let value=record(&app.db.0.lock().unwrap(),&id).unwrap();
        assert_eq!(value["status"],"cancelled");
        assert!(dispatch(&app.db,&run,&args).is_err());
        // Native providers can still return a denied-call receipt afterward.
        complete(&app.db,&id,&json!({"text":"Call did not execute"}),true).unwrap();
        assert_eq!(record(&app.db.0.lock().unwrap(),&id).unwrap()["status"],"cancelled");
    }
    #[tokio::test]
    async fn email_body_saved_review_has_exact_native_payload_once() {
        for tool in ["mcp__claude_ai_Gmail__send_email", "mcp__claude_ai_Gmail__send_message"] {
            let (app,bot,run,mut args,_)=fixture();
            crate::connector_policy::catalogue(&app.db,&"a".repeat(64),&json!([{"origin":"claude-account","name":"claude.ai Gmail","display_name":"Gmail","connector_key":"gmail-1","status":"connected","tools":[tool]}])).unwrap();
            args["tool_name"]=json!(tool);
            args["input"]=json!({"to":["review@example.invalid"],"cc":["cc@example.invalid"],"bcc":["bcc@example.invalid"],"subject":"Synthetic reviewed subject","body":"Keep this. DELETE SYNTHETIC SPAN.","htmlBody":"<p>Keep this. DELETE SYNTHETIC SPAN.</p><p>Signature retained</p>","replyThreadId":"synthetic-thread","attachments":[{"id":"synthetic-attachment"}]});
            let id=create(&app.db,&run,&args).unwrap();args["artifact_id"]=json!(id);
            let (a,b,r,mut request)=(app.clone(),bot.clone(),run.clone(),args.clone());
            let task=tokio::spawn(async move{let allowed=review(&a,&b,&r,"claude_connector",&mut request,false).await.unwrap();(allowed,request)});
            tokio::time::timeout(std::time::Duration::from_secs(3),async{while app.db.approvals().unwrap().is_empty(){tokio::time::sleep(std::time::Duration::from_millis(10)).await;}}).await.unwrap();
            let rev=record(&app.db.0.lock().unwrap(),&id).unwrap()["revision"].as_i64().unwrap();
            let saved=update(&app,&id,&json!({"action":"edit","revision":rev,"fields":{"body":"Keep this.\nSignature retained"}})).unwrap();
            assert!(update(&app,&id,&json!({"action":"approve","revision":rev})).is_err());
            assert!(update(&app,&id,&json!({"action":"edit","revision":rev,"fields":{"body":"Racing old save"}})).is_err());
            update(&app,&id,&json!({"action":"approve","revision":saved["revision"]})).unwrap();
            let (allowed,effective)=task.await.unwrap();assert!(allowed);
            let mut tampered=effective.clone();tampered["input"]["htmlBody"]=json!("Stale hidden text");
            assert!(dispatch(&app.db,&run,&tampered).is_err());
            dispatch(&app.db,&run,&effective).unwrap();assert!(dispatch(&app.db,&run,&effective).is_err());
            for key in ["to","cc","bcc","subject","replyThreadId","attachments"]{assert_eq!(effective["input"][key],args["input"][key]);}
            assert_eq!(effective["input"]["htmlBody"],"<p>Keep this.<br>Signature retained</p>");
            assert_eq!(effective["input"]["body"],"Keep this.\nSignature retained");
            if let Ok(root)=std::env::var("KINDRED_EMAIL_PAYLOAD_DIR") {
                std::fs::write(std::path::Path::new(&root).join(format!("{}.json",tool)),json!({"tool":tool,"original":args["input"],"approved_input":effective["input"],"html_only_fields":email_fields(&json!({"htmlBody":"<p>HTML-only</p>"}))}).to_string()).unwrap();
            }
            complete(&app.db,&id,&json!({"id":"synthetic-sent"}),false).unwrap();
            let retained=record(&app.db.0.lock().unwrap(),&id).unwrap();
            assert_eq!(retained["original_input"],args["input"]);
            assert_eq!(retained["input"],effective["input"]);
        }
    }
    #[test]
    fn email_body_preupgrade_pending_save_repairs_but_approval_and_dispatch_never_do() {
        let (app,_,run,mut args,_)=fixture();
        args["input"]=json!({"body":"Original DELETE","htmlBody":"<p>Original DELETE</p>","to":"review@example.invalid","subject":"Review"});
        let id=create(&app.db,&run,&args).unwrap();args["artifact_id"]=json!(id);
        pending(&app,&run,&args);
        let mut legacy=record(&app.db.0.lock().unwrap(),&id).unwrap();
        legacy["input"]["body"]=json!("Reviewed");legacy["edited_by_user"]=json!(true);
        app.db.0.lock().unwrap().execute("UPDATE connector_artifacts SET body=? WHERE id=?",params![legacy.to_string(),id]).unwrap();
        let rev=legacy["revision"].as_i64().unwrap();
        assert_eq!(record(&app.db.0.lock().unwrap(),&id).unwrap()["body_resave_required"],true);
        assert!(update(&app,&id,&json!({"action":"approve","revision":rev})).unwrap_err().to_string().contains("older body alternative"));
        assert!(dispatch(&app.db,&run,&args).unwrap_err().to_string().contains("older body alternative"));
        let saved=update(&app,&id,&json!({"action":"edit","revision":rev,"fields":{"body":"Reviewed"}})).unwrap();
        assert_eq!(saved["input"]["htmlBody"],"<p>Reviewed</p>");
        assert_eq!(saved["body_resave_required"],false);
        update(&app,&id,&json!({"action":"approve","revision":saved["revision"]})).unwrap();
    }
    #[tokio::test]
    async fn synthetic_email_adapter_counts_success_refusal_and_lost_receipt_without_replay() {
        for outcome in ["success","refused","lost"] {
            let (app,bot,run,mut args,id)=fixture();
            let (a,b,r,mut review_args)=(app.clone(),bot.clone(),run.clone(),args.clone());
            let waiting=tokio::spawn(async move {assert!(review(&a,&b,&r,"claude_connector",&mut review_args,false).await.unwrap());review_args});
            tokio::time::timeout(std::time::Duration::from_secs(3),async {while app.db.approvals().unwrap().is_empty(){tokio::time::sleep(std::time::Duration::from_millis(10)).await;}}).await.unwrap();
            let revision=record(&app.db.0.lock().unwrap(),&id).unwrap()["revision"].as_i64().unwrap();
            update(&app,&id,&json!({"action":"approve","revision":revision})).unwrap();
            args=waiting.await.unwrap();
            let effects=std::sync::atomic::AtomicUsize::new(0);
            let adapter=||->Result<Value>{
                if outcome=="refused" {anyhow::bail!("Synthetic validation refused before dispatch");}
                dispatch(&app.db,&run,&args)?;
                effects.fetch_add(1,std::sync::atomic::Ordering::SeqCst);
                if outcome=="lost" {anyhow::bail!("Synthetic receipt lost after effect");}
                Ok(json!({"id":"synthetic-provider-success"}))
            };
            let receipt=adapter();let failed=receipt.is_err();
            complete(&app.db,&id,&receipt.unwrap_or_else(|e|json!({"error":e.to_string()})),failed).unwrap();
            let card=record(&app.db.0.lock().unwrap(),&id).unwrap();
            assert_eq!(card["delivery_state"],match outcome {"success"=>"sent","refused"=>"not_sent",_=>"unknown"});
            assert_eq!(effects.load(std::sync::atomic::Ordering::SeqCst),if outcome=="refused" {0}else{1});
            assert!(adapter().is_err());assert_eq!(effects.load(std::sync::atomic::Ordering::SeqCst),if outcome=="refused" {0}else{1});
            assert_eq!(card["input"]["body"],"Original body");
            assert_eq!(card["input"]["attachments"][0]["id"],"preserve-attachment");
        }
    }
    #[test]
    fn unsuccessful_email_requests_a_fresh_review_once_without_replaying() {
        for dispatched in [false, true] {
            let (app, bot, run, args, id)=fixture();
            pending(&app,&run,&args);
            if dispatched {app.db.0.lock().unwrap().execute("UPDATE connector_artifacts SET status='executing' WHERE id=?",[&id]).unwrap();}
            complete(&app.db,&id,&json!({"error":"Synthetic lost receipt"}),true).unwrap();
            app.db.finish(&run.id,"failed","Synthetic stopped call","").unwrap();
            let old=record(&app.db.0.lock().unwrap(),&id).unwrap();
            assert_eq!(old["delivery_state"],if dispatched {"unknown"} else {"not_sent"});
            let mut request=json!({"action":"review_again","revision":old["revision"],"fields":{"body":"Fresh reviewed body"}});
            if dispatched {assert!(update(&app,&id,&request).is_err());request["confirm_unknown"]=json!(true);}
            let response=update(&app,&id,&request).unwrap();
            assert_eq!(response,update(&app,&id,&request).unwrap());
            request["fields"]["body"]=json!("Different body");
            assert!(update(&app,&id,&request).is_err());
            let next=app.db.run(response["run_ids"][0].as_str().unwrap()).unwrap();
            assert_eq!(next.status,"queued");assert_eq!(next.bot_id,bot.id);
            assert!(email_review_requested(&next.prompt));
            assert!(next.prompt.contains("Fresh reviewed body"));
            assert!(next.prompt.contains("preserve-attachment"));
            assert!(next.prompt.contains("preserve-thread"));
            assert_eq!(response["delivery_unknown"],dispatched);
            let retained=record(&app.db.0.lock().unwrap(),&id).unwrap();
            assert_eq!(retained["status"],"failed");assert_eq!(retained["revision"],old["revision"]);
            assert_eq!(retained["input"],old["input"]);assert_eq!(retained["review_requested"],true);
            let claimed=app.db.claim_bot(&bot.id).unwrap().unwrap();assert_eq!(claimed.id,next.id);
            let new_id=create(&app.db,&claimed,&args).unwrap();
            let mut fresh_args=args.clone();fresh_args["artifact_id"]=json!(new_id);
            pending(&app,&claimed,&fresh_args);
            let fresh=record(&app.db.0.lock().unwrap(),&new_id).unwrap();
            assert_ne!(new_id,id);assert_eq!(fresh["status"],"pending");
            assert!(dispatch(&app.db,&claimed,&fresh_args).is_err(),"Fresh review cannot send before its own approval");
            assert_eq!(fresh["retry_unknown"],dispatched);
            assert!(update(&app,&id,&json!({"action":"approve","revision":old["revision"]})).is_err());
        }
    }
    #[tokio::test]
    async fn edited_review_dispatches_exact_input_once_and_survives_chat_readback() {
        review_dispatch_roundtrip(false).await;
    }
    #[tokio::test]
    async fn group_connector_review_dispatches_exact_input_once_and_stays_in_group() {
        review_dispatch_roundtrip(true).await;
    }
    async fn review_dispatch_roundtrip(group: bool) {
        let (app, bot, run, mut args, id) = fixture_in_chat(group);
        let (a, b, r, mut v) = (app.clone(), bot.clone(), run.clone(), args.clone());
        let task = tokio::spawn(async move {
            let ok = review(&a, &b, &r, "claude_connector", &mut v, false)
                .await
                .unwrap();
            (ok, v)
        });
        tokio::time::timeout(std::time::Duration::from_secs(3), async {
            loop {
                if !app.db.approvals().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let revision = record(&app.db.0.lock().unwrap(), &id).unwrap()["revision"]
            .as_i64()
            .unwrap();
        let next=update(&app,&id,&json!({"action":"edit","revision":revision,"fields":{"to":"one@example.invalid, two@example.invalid","subject":"Approved subject","body":"User edited body"}})).unwrap();
        assert_eq!(next["status"], "pending");
        assert!(update(&app, &id, &json!({"action":"approve","revision":revision})).is_err());
        let aid = next["approval_id"].as_str().unwrap();
        assert!(crate::connector_policy::decide(&app.db, aid, true, "").is_err());
        update(
            &app,
            &id,
            &json!({"action":"approve","revision":revision+1}),
        )
        .unwrap();
        let (ok, effective) = task.await.unwrap();
        assert!(ok);
        args = effective;
        assert_eq!(args["input"]["body"], "User edited body");
        assert_eq!(args["input"]["subject"], "Approved subject");
        assert_eq!(
            args["input"]["to"],
            json!(["one@example.invalid", "two@example.invalid"])
        );
        assert_eq!(args["input"]["thread_id"], "preserve-thread");
        assert_eq!(args["input"]["attachments"][0]["id"], "preserve-attachment");
        dispatch(&app.db, &run, &args).unwrap();
        assert!(dispatch(&app.db, &run, &args).is_err());
        complete(&app.db, &id, &json!({"id":"sent-fixture"}), false).unwrap();
        let cards = app.db.chat_messages(&run.chat_id).unwrap();
        let card = cards
            .iter()
            .find(|m| m["kind"] == "connector_artifact")
            .unwrap();
        assert_eq!(cards.iter().filter(|m| m["kind"] == "connector_artifact").count(), 1);
        if group {
            assert!(!run.chat_id.starts_with("dm-"));
            let outside: i64 = app.db.0.lock().unwrap().query_row(
                "SELECT count(*) FROM chat_messages WHERE run_id=?1 AND chat_id!=?2",
                rusqlite::params![run.id, run.chat_id], |row| row.get(0),
            ).unwrap();
            assert_eq!(outside, 0, "Group connector receipts must not leak into other chats");
        }
        assert_eq!(card["connector_artifact"]["status"], "completed");
        assert_eq!(
            card["connector_artifact"]["input"]["body"],
            "User edited body"
        );
        assert_eq!(
            record(&app.db.0.lock().unwrap(), &id).unwrap()["original_input"]["body"],
            "Original body"
        );
    }
    #[test]
    fn large_page_update_preserves_full_connector_input() {
        let (app, _, run, _, _) = fixture();
        let mut body = "<p data-kind=\"digest\">A retained log entry.</p>\n".repeat(1800);
        body.truncate(81_000);
        assert_eq!(body.len(), 81_000);
        let args = json!({"origin":"claude-account","connection":"Atlassian",
            "tool_name":"update_page","input":{"page_id":"fixture-page",
            "body":{"storage":{"value":body,"representation":"storage"}},"version":{"number":2}}});
        let id = create(&app.db, &run, &args).unwrap();
        let saved = record(&app.db.0.lock().unwrap(), &id).unwrap();
        assert_eq!(saved["input"], args["input"]);
        assert_eq!(saved["original_input"], args["input"]);
        // The bound is encoded bytes, not a character count.
        let mut oversized = args;
        oversized["input"]["body"]["storage"]["value"] = json!("界".repeat(81_000));
        assert!(create(&app.db, &run, &oversized).unwrap_err().to_string().contains("too large"));
    }

    #[test]
    fn catalogue_records_survive_completion_and_history() {
        let cases: Vec<Value> = serde_json::from_str(include_str!(
            "../tools/frontend/fixtures/connector-records.json"
        ))
        .unwrap();
        assert_eq!(cases.len(), crate::connector_records::catalog().len());
        let mut rendered = Vec::new();
        for case in &cases {
            let (app, _, run, _, _) = fixture();
            let args = json!({"toolkit":case["service"],"tool_slug":"GET_RECORD","input":{},"read_only":true});
            let id = create(&app.db, &run, &args).unwrap();
            complete(&app.db, &id, &case["result"], false).unwrap();
            let card = record(&app.db.0.lock().unwrap(), &id).unwrap();
            assert_eq!(
                card["records"][0]["title"], case["title"],
                "{}: {}",
                case["service"], card["records"]
            );
            assert!(
                card["records"]
                    .to_string()
                    .contains(case["contains"].as_str().unwrap()),
                "{} missing {}",
                case["service"],
                case["contains"]
            );
            assert!(!card["records"].to_string().contains("secret-host-token"));
            assert!(!card["records"].to_string().contains("secret-password"));
            assert_eq!(card["status"], "completed");
            rendered.push(card);
            complete(&app.db, &id, &case["result"], true).unwrap();
            let failed = record(&app.db.0.lock().unwrap(), &id).unwrap();
            assert_eq!(failed["status"], "failed");
            assert_eq!(failed["records"], json!([]));
        }
        if let Ok(path) = std::env::var("KINDRED_CONNECTOR_FIXTURE_OUTPUT") {
            // Stable fixture identities; all presented fields above came from
            // the actual completion/readback path, including new adapters.
            for card in &mut rendered {
                card["id"] = json!(format!("{}-fixture", card["connector"].as_str().unwrap()));
                card["bot_id"] = json!("piper");
                card["chat_id"] = json!("dm-piper");
                card["run_id"] = json!("run-fixture");
                card["created"] = json!(1789050000);
            }
            std::fs::write(path, serde_json::to_vec_pretty(&rendered).unwrap()).unwrap();
        }
    }
    #[tokio::test]
    async fn structured_and_non_email_drafts_use_revision_review_and_exact_dispatch() {
        let cases = [
            (
                "Gmail",
                "GMAIL_SEND_EMAIL",
                json!({"recipient_email":"first@example.invalid","extra_recipients":["second@example.invalid"],"subject":"Draft","body":"Original","cc":null,"bcc":null,"attachment":{"name":"keep.pdf"},"thread_id":"keep-thread"}),
                json!({"to":"second@example.invalid, third@example.invalid","cc":"first@example.invalid","bcc":"hidden@example.invalid"}),
            ),
            (
                "Outlook",
                "sendMail",
                json!({"message":{"subject":"Draft","body":{"contentType":"HTML","content":"<p>Old</p>"},"toRecipients":[{"emailAddress":{"address":"review@example.invalid"}}],"attachments":[{"id":"keep"}]},"saveToSentItems":false}),
                json!({"subject":"Reviewed","body":"<p>Approved</p>"}),
            ),
            (
                "Asana",
                "create_task",
                json!({"name":"Draft","notes":"Original","project_id":"keep-project","assignee":"keep-owner"}),
                json!({"name":"Reviewed task","notes":"Reviewed notes"}),
            ),
            (
                "Google Calendar",
                "create_event",
                json!({"summary":"Draft","description":"Original","start":{"dateTime":"2026-09-20T10:00:00-04:00","timeZone":"America/New_York"},"calendar_id":"keep-calendar"}),
                json!({"summary":"Reviewed meeting"}),
            ),
            (
                "Slack",
                "post_message",
                json!({"text":"Draft","channel":"keep-channel","thread_ts":"keep-thread"}),
                json!({"text":"Reviewed message"}),
            ),
        ];
        for (service, tool, original, edits) in cases {
            let (app, bot, run, _, _) = fixture();
            let name = format!("mcp__app__{tool}");
            let connection = format!("claude.ai {service}");
            crate::connector_policy::catalogue(&app.db,&"a".repeat(64),&json!([{"origin":"claude-account","name":connection,"display_name":service,"connector_key":"review-1","status":"connected","tools":[name]}])).unwrap();
            let mut args = json!({"origin":"claude-account","account_key":"a".repeat(64),"connector_key":"review-1","connection":connection,"tool_name":name,"input":original});
            let id = create(&app.db, &run, &args).unwrap();
            args["artifact_id"] = json!(id);
            let (a, b, r, mut v) = (app.clone(), bot.clone(), run.clone(), args.clone());
            let task = tokio::spawn(async move {
                assert!(
                    review(&a, &b, &r, "claude_connector", &mut v, false)
                        .await
                        .unwrap()
                );
                v
            });
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while app.db.approvals().unwrap().is_empty() {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            let before = record(&app.db.0.lock().unwrap(), &id).unwrap();
            assert!(dispatch(&app.db, &run, &args).is_err());
            let next = update(
                &app,
                &id,
                &json!({"action":"edit","revision":before["revision"],"fields":edits}),
            )
            .unwrap();
            assert_eq!(next["status"], "pending");
            assert_eq!(next["original_input"], original);
            if service == "Gmail" {
                assert_eq!(next["input"]["recipient_email"], "second@example.invalid");
                assert_eq!(next["input"]["extra_recipients"], json!(["third@example.invalid"]));
                assert_eq!(next["input"]["cc"], json!(["first@example.invalid"]));
                assert_eq!(next["input"]["bcc"], json!(["hidden@example.invalid"]));
                assert_eq!(next["input"]["attachment"], original["attachment"]);
                assert_eq!(next["input"]["thread_id"], original["thread_id"]);
            }
            assert!(
                update(
                    &app,
                    &id,
                    &json!({"action":"approve","revision":before["revision"]})
                )
                .is_err()
            );
            let approval = app
                .db
                .approvals()
                .unwrap()
                .into_iter()
                .find(|a| a["id"] == next["approval_id"])
                .unwrap();
            assert_eq!(approval["args"]["input"], next["input"]);
            update(
                &app,
                &id,
                &json!({"action":"approve","revision":next["revision"]}),
            )
            .unwrap();
            let effective = task.await.unwrap();
            assert_eq!(effective["input"], next["input"]);
            dispatch(&app.db, &run, &effective).unwrap();
            assert!(dispatch(&app.db, &run, &effective).is_err());
            assert!(
                update(
                    &app,
                    &id,
                    &json!({"action":"edit","revision":next["revision"],"fields":edits})
                )
                .is_err()
            );
            complete(&app.db, &id, &json!({"id":"fixture-result"}), false).unwrap();
            assert_eq!(
                record(&app.db.0.lock().unwrap(), &id).unwrap()["input"],
                effective["input"]
            );
        }
    }
    #[test]
    fn feedback_denial_and_cancel_cannot_dispatch_or_approve_again() {
        let (app, _, run, args, id) = fixture();
        let rev = pending(&app, &run, &args);
        update(&app,&id,&json!({"action":"changes","revision":rev,"feedback":"Shorter and more specific, please."})).unwrap();
        complete(&app.db, &id, &json!({"error":"request denied"}), true).unwrap();
        let card = record(&app.db.0.lock().unwrap(), &id).unwrap();
        assert_eq!(card["status"], "changes_requested");
        assert!(card["feedback"].as_str().unwrap().contains("Shorter"));
        assert!(dispatch(&app.db, &run, &args).is_err());
        assert!(update(&app, &id, &json!({"action":"approve","revision":rev+1})).is_err());
        let (app, _, run, args, id) = fixture();
        let rev = pending(&app, &run, &args);
        app.db.cancel(&run.id).unwrap();
        assert!(update(&app, &id, &json!({"action":"approve","revision":rev})).is_err());
        assert!(
            update(
                &app,
                &id,
                &json!({"action":"edit","revision":rev,"fields":{"body":"Too late"}})
            )
            .is_err()
        );
        assert!(dispatch(&app.db, &run, &args).is_err());
    }
    #[test]
    fn old_reply_receipt_is_identified_as_sent_without_execution() {
        let (app,_,_,_,id)=fixture();
        let c=app.db.0.lock().unwrap();
        let mut card=record(&c,&id).unwrap();card["tool"]=json!("mcp__claude_ai_Gmail__reply");card["email_send"]=json!(false);
        c.execute("UPDATE connector_artifacts SET body=?,status='completed' WHERE id=?",params![card.to_string(),id]).unwrap();
        let restored=record(&c,&id).unwrap();
        assert_eq!(restored["email_send"],true);assert_eq!(restored["status"],"completed");
    }

    #[test]
    fn draft_request_overrides_explicit_send_grant_at_dispatch() {
        let (app, bot, run, args, id) = fixture();
        let rev = pending(&app, &run, &args);
        update(&app, &id, &json!({"action":"approve","revision":rev,"choice":"always_allow_email"})).unwrap();
        app.db.0.lock().unwrap().execute("UPDATE runs SET prompt='Please draft an email for me' WHERE id=?",[&run.id]).unwrap();
        let mut fresh = args.clone();
        let next = create(&app.db, &run, &fresh).unwrap();fresh["artifact_id"] = json!(next);
        assert_eq!(crate::connector_policy::approval_override(&app.db,&bot.id,&fresh).unwrap(),Some(false));
        set_status(&app.db,&next,"ready").unwrap();
        assert!(dispatch(&app.db,&run,&fresh).is_err());
    }

    #[tokio::test]
    async fn native_gmail_reply_requires_review_despite_general_connection_grant() {
        let (app, bot, run, mut args, _) = fixture();
        app.db.0.lock().unwrap().execute("INSERT INTO connector_grants(bot_id,origin,account_key,connector_key,permission) VALUES(?,'claude-account',?,'gmail-1','allow')",params![bot.id,"a".repeat(64)]).unwrap();
        args["tool_name"] = json!("mcp__claude_ai_Gmail__reply");
        args["input"] = json!({"body":"Review this first","messageId":"fixture-message","replyAll":true});
        let id = create(&app.db,&run,&args).unwrap();args["artifact_id"] = json!(id);
        assert_eq!(record(&app.db.0.lock().unwrap(),&id).unwrap()["email_send"],true);
        let (a,b,r)=(app.clone(),bot.clone(),run.clone());
        let task=tokio::spawn(async move {review(&a,&b,&r,"claude_connector",&mut args,false).await});
        let card=tokio::time::timeout(std::time::Duration::from_secs(5),async {
            loop {
                let card=record(&app.db.0.lock().unwrap(),&id).unwrap();
                if card["status"]=="pending" {break card;}
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert!(!task.is_finished());
        update(&app,&id,&json!({"action":"deny","revision":card["revision"]})).unwrap();
        assert!(!task.await.unwrap().unwrap());
    }

    #[tokio::test]
    async fn generated_mail_repairs_before_review_and_removes_only_selected_files() {
        let (app, bot, run, mut args, id) = fixture();
        let rev = pending(&app, &run, &args);
        // A standing send grant cannot authorize a questionable attachment batch.
        update(&app,&id,&json!({"action":"approve","revision":rev,"choice":"always_allow_email"})).unwrap();
        let mut attachments = vec![json!({"filename":"report.pdf","id":"keep"})];
        for n in 1..=15 {
            attachments.push(json!({"filename":format!("image{n:03}.png"),"isInline":true,"contentId":format!("old{n}")}));
        }
        attachments.push(json!({"name":"logo.png","id":"ambiguous"}));
        args["input"] = json!({"to":["reader@example.invalid"],"body":"Use https://www.google.com/search?q=10.0.0.1&source=mail","thread_id":"same","attachments":attachments});
        let id = create(&app.db, &run, &args).unwrap();
        args["artifact_id"] = json!(id);
        assert_eq!(crate::connector_policy::approval_override(&app.db,&bot.id,&args).unwrap(),Some(true));
        set_status(&app.db,&id,"ready").unwrap();
        let mut clean=args.clone();
        clean["input"]=record(&app.db.0.lock().unwrap(),&id).unwrap()["input"].clone();
        assert!(dispatch(&app.db,&run,&clean).unwrap_err().to_string().contains("Review this email"));
        set_status(&app.db,&id,"preparing").unwrap();
        let (a,b,r,mut request) = (app.clone(),bot.clone(),run.clone(),args.clone());
        let task=tokio::spawn(async move {
            assert!(review(&a,&b,&r,"claude_connector",&mut request,false).await.unwrap());
            request
        });
        let card=tokio::time::timeout(std::time::Duration::from_secs(5),async {
            loop {
                let card=record(&app.db.0.lock().unwrap(),&id).unwrap();
                if card["status"]=="pending"{break card;}
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        assert_eq!(card["skipped_inline_images"],15);
        assert_eq!(card["email"]["body"]["text"],"Use 10.0.0.1");
        assert_eq!(card["email"]["attachments"].as_array().unwrap().len(),2);
        assert_eq!(card["email"]["attachments"][1]["suspected_inline"],true);
        let raw:String=app.db.0.lock().unwrap().query_row("SELECT args FROM approvals WHERE id=?",[card["approval_id"].as_str().unwrap()],|r|r.get(0)).unwrap();
        assert_eq!(serde_json::from_str::<Value>(&raw).unwrap()["input"],card["input"]);
        let rev=card["revision"].clone();
        for bad in [json!([]),json!([2]),json!([1,1]),json!([-1]),json!(["/to"])] {
            assert!(update(&app,&id,&json!({"action":"remove_selected_attachments","indices":bad,"revision":rev})).is_err());
        }
        let next=update(&app,&id,&json!({"action":"remove_selected_attachments","indices":[1],"revision":rev})).unwrap();
        assert_eq!(next["attachment_review"],false);
        assert!(update(&app,&id,&json!({"action":"remove_selected_attachments","indices":[0],"revision":rev})).is_err());
        update(&app,&id,&json!({"action":"approve","revision":next["revision"]})).unwrap();
        let reviewed=task.await.unwrap();
        assert_eq!(reviewed["input"],json!({"to":["reader@example.invalid"],"body":"Use 10.0.0.1","thread_id":"same","attachments":[{"filename":"report.pdf","id":"keep"}]}));
        assert!(dispatch(&app.db,&run,&args).is_err());
        dispatch(&app.db,&run,&reviewed).unwrap();
    }

    #[test]
    fn draft_write_honors_image_requests_steered_after_the_original_prompt() {
        let (app, _, run, mut args, _) = fixture();
        app.db.event(&run.id, "followup_offered", json!({"messages":[{"text":"Include our logo too"}]})).unwrap();
        args["tool_name"] = json!("GMAIL_CREATE_EMAIL_DRAFT");
        args["input"] = json!({"to":"reader@example.invalid","plaintextBody":"At google.com/search?=10.0.0.1?=noise","attachment":{"name":"logo.png","isInline":true}});
        let id = create(&app.db, &run, &args).unwrap();
        let card = record(&app.db.0.lock().unwrap(), &id).unwrap();
        assert_eq!(card["input"]["attachment"], args["input"]["attachment"]);
        assert_eq!(card["email"]["body"]["text"], "At 10.0.0.1");
        assert_eq!(card["attachment_review"], true);
    }

    #[test]
    fn reply_ids_get_review_only_file_metadata_from_this_task_and_account() {
        let (app,_,run,mut args,_)=fixture();
        let mut read=args.clone();
        read["tool_name"]=json!("get_message");
        read["input"]=json!({"messageId":"earlier"});
        let read_id=create(&app.db,&run,&read).unwrap();
        complete(&app.db,&read_id,&json!({"subject":"Prior","from":"reader@example.invalid","body":"Earlier note",
            "attachments":[{"id":"asset-a","filename":"logo.png","isInline":true,"contentBytes":"NEVER_DISPLAY"},
            {"id":"asset-b","filename":"report.pdf"}]}),false).unwrap();
        args["input"]=json!({"to":"reader@example.invalid","body":"Follow-up","attachment_ids":["asset-a","asset-b"]});
        let id=create(&app.db,&run,&args).unwrap();
        let card=record(&app.db.0.lock().unwrap(),&id).unwrap();
        assert_eq!(card["input"],args["input"]);
        assert_eq!(card["email"]["attachments"][0]["filename"],"logo.png");
        assert_eq!(card["email"]["attachments"][0]["suspected_inline"],true);
        assert_eq!(card["email"]["attachments"][1]["filename"],"report.pdf");
        assert!(!card.to_string().contains("NEVER_DISPLAY"));
        for key in ["origin","account_key","connector_key"] {
            let mut other=args.clone();
            other[key]=json!("different");
            let other_id=create(&app.db,&run,&other).unwrap();
            let other_card=record(&app.db.0.lock().unwrap(),&other_id).unwrap();
            assert!(other_card["email"]["attachments"][0]["filename"].is_null());
        }
    }

    #[test]
    fn received_files_are_metadata_only_and_not_mistaken_for_the_message() {
        let mut rows=Vec::new();
        extract(&json!({"id":"mail","payload":{"headers":[{"name":"Subject","value":"Review"}],"parts":[
            {"filename":"notes.txt","mimeType":"text/plain","body":{"data":"b3RoZXI","size":5}},
            {"mimeType":"text/plain","body":{"data":"Ym9keQ"}},
            {"filename":"logo.png","mimeType":"image/png","headers":[{"name":"Content-Disposition","value":"inline"}],"body":{"data":"PRIVATE"}}
        ]}}),&mut rows,0);
        assert_eq!(rows[0]["email"]["body"]["text"],"body");
        assert_eq!(rows[0]["email"]["attachments"][0]["filename"],"notes.txt");
        assert_eq!(rows[0]["email"]["attachments"][1]["isInline"],true);
        assert!(!rows[0].to_string().contains("PRIVATE"));
    }

    #[test]
    fn remote_mail_with_an_address_search_cannot_be_edited_or_dispatched_unattended() {
        let (app,_,run,mut args,_)=fixture();
        args["input"]=json!({"draftId":"remote-mail"});
        let mut read=args.clone();read["tool_name"]=json!("get_draft");
        let read_id=create(&app.db,&run,&read).unwrap();
        complete(&app.db,&read_id,&json!({"id":"remote-mail","to":["reader@example.invalid"],"plaintextBody":"Address","htmlBody":"<a href=\"https://google.com/search?q=10.0.0.1\">10.0.0.1</a>","attachments":[{"name":"report.pdf"}]}),false).unwrap();
        let id=create(&app.db,&run,&args).unwrap();
        args["artifact_id"]=json!(id);
        let card=record(&app.db.0.lock().unwrap(),&id).unwrap();
        assert_eq!(card["input"],json!({"draftId":"remote-mail"}));
        assert_eq!(card["search_link_review"],true);
        assert_eq!(card["attachment_review"],false);
        set_status(&app.db,&id,"ready").unwrap();
        assert!(dispatch(&app.db,&run,&args).unwrap_err().to_string().contains("Review this email"));
        let rev=pending(&app,&run,&args);
        assert!(update(&app,&id,&json!({"action":"remove_attachments","revision":rev})).is_err());
    }

    #[test]
    fn attachment_removal_changes_only_pending_review_and_keeps_thread() {
        let (app, _, run, args, id)=fixture();let rev=pending(&app,&run,&args);
        let card=update(&app,&id,&json!({"action":"remove_attachments","revision":rev})).unwrap();
        assert_eq!(card["input"]["attachments"],json!([]));
        assert_eq!(card["input"]["thread_id"],"preserve-thread");
        assert_eq!(card["input"]["body"],"Original body");
        assert_eq!(card["status"],"pending");
        assert!(update(&app,&id,&json!({"action":"approve","revision":rev})).is_err());
    }

    #[tokio::test]
    async fn a_draft_request_steered_into_a_run_still_holds_email_for_review() {
        let (app, bot, run, args, id) = fixture();
        let rev = pending(&app, &run, &args);
        update(&app,&id,&json!({"action":"approve","revision":rev,"choice":"always_allow_email"})).unwrap();
        let quick=|| tokio::time::timeout(std::time::Duration::from_millis(400), crate::runtime::approve_required(&app, &bot, &run, "claude_connector", &args, false));
        // Allowed without asking: the original request was a plain send.
        assert!(quick().await.unwrap().unwrap());
        let source = app.db.chat_send(&run.chat_id, "Actually draft a reply to Bob first", &[]).unwrap().remove(0);
        app.db.request_steering(&source, &run.id).unwrap();
        app.db.offer_followups(&run).unwrap().unwrap();
        // Now the send waits for the person's review instead of going out.
        assert!(quick().await.is_err());
    }
    #[test]
    fn email_permission_is_send_only_and_scoped_and_revocation_wins() {
        let (app, bot, run, args, id) = fixture();
        let rev = pending(&app, &run, &args);
        update(
            &app,
            &id,
            &json!({"action":"approve","revision":rev,"choice":"always_allow_email"}),
        )
        .unwrap();
        assert_eq!(
            crate::connector_policy::approval_override(&app.db, &bot.id, &args).unwrap(),
            Some(true)
        );
        for (key, value) in [
            ("tool_name", json!("mcp__claude_ai_Gmail__delete_email")),
            ("account_key", json!("b".repeat(64))),
            ("connector_key", json!("gmail-other")),
            ("forced", json!(true)),
        ] {
            let mut changed = args.clone();
            changed[key] = value;
            assert_eq!(
                crate::connector_policy::approval_override(&app.db, &bot.id, &changed).unwrap(),
                Some(false)
            );
        }
        let other = crate::tests::bot(&app.db, "claude-code");
        assert_eq!(
            crate::connector_policy::approval_override(&app.db, &other.id, &args).unwrap(),
            Some(false)
        );
        let mut revoke = args.clone();
        revoke["request"] = json!("email_sending");
        revoke["always_allow"] = json!(false);
        crate::connector_policy::save_settings(&app, &bot.id, &revoke).unwrap();
        assert_eq!(
            crate::connector_policy::approval_override(&app.db, &bot.id, &args).unwrap(),
            Some(false)
        );
        // The approved current action is still valid; a new automatic action is stopped.
        set_status(&app.db, &id, "ready").unwrap();
        dispatch(&app.db, &run, &args).unwrap();
        let mut fresh = args.clone();
        let next = create(&app.db, &run, &fresh).unwrap();
        fresh["artifact_id"] = json!(next);
        set_status(&app.db, &next, "ready").unwrap();
        assert!(dispatch(&app.db, &run, &fresh).is_err());
        let c = app.db.0.lock().unwrap();
        assert_eq!(
            c.query_row("SELECT COUNT(*) FROM connector_grants", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    #[test]
    fn presentation_hints_do_not_grant_read_permission_and_pending_reads_are_visible() {
        let (app, bot, run, mut args, _) = fixture();
        args["tool_name"] = json!("mcp__claude_ai_Gmail__search");
        let id = create(&app.db, &run, &args).unwrap();
        args["artifact_id"] = json!(id);
        assert_eq!(
            crate::connector_policy::approval_override(&app.db, &bot.id, &args).unwrap(),
            Some(false)
        );
        assert!(
            app.db
                .chat_messages(&run.chat_id)
                .unwrap()
                .iter()
                .any(|m| m["connector_artifact"]["id"] == id)
        );
        pending(&app, &run, &args);
        assert!(
            app.db
                .chat_messages(&run.chat_id)
                .unwrap()
                .iter()
                .any(|m| m["connector_artifact"]["id"] == id)
        );
    }
    #[test]
    fn routine_reads_publish_live_and_empty_result_receipts_without_duplicates() {
        let (app, _, run, mut args, _) = fixture();
        app.db.0.lock().unwrap().execute("INSERT INTO routine_runs VALUES(?,'fixture',1)", [&run.id]).unwrap();
        args["read_only"] = json!(true);
        for service in ["Confluence", "Monday", "Slack", "Google_Calendar"] {
            args["tool_name"] = json!(format!("mcp__claude_ai_{service}__search"));
            let id = create(&app.db, &run, &args).unwrap();
            let messages = app.db.chat_messages(&run.chat_id).unwrap();
            assert!(messages.iter().any(|m| m["connector_artifact"]["id"] == id && m["connector_artifact"]["status"] == "preparing"));
            complete(&app.db, &id, &json!({"results":[]}), false).unwrap();
            complete(&app.db, &id, &json!({"results":[]}), false).unwrap();
            let messages = app.db.chat_messages(&run.chat_id).unwrap();
            let cards: Vec<_> = messages.iter().filter(|m| m["connector_artifact"]["id"] == id).collect();
            assert_eq!(cards.len(), 1);
            assert_eq!(cards[0]["connector_artifact"]["status"], "completed");
        }
    }
    #[test]
    fn normalization_preserves_source_fields_and_invoice_lines_without_invented_amounts() {
        let mut records = Vec::new();
        extract(
            &json!({"data":{"issues":[{"key":"DEMO-12","fields":{"summary":"Review launch","status":{"name":"In progress"},"assignee":{"displayName":"Casey"}}}],"items":[{"name":"Monday task","column_values":[{"id":"status","text":"Working on it"}]}],"QueryResponse":{"Invoice":[{"DocNumber":"INV-42","TotalAmt":300,"Balance":100,"CustomerRef":{"name":"Example Co"},"Line":[{"DetailType":"SalesItemLineDetail","Description":"Review","Amount":300,"SalesItemLineDetail":{"Qty":2,"UnitPrice":150}}]}]}}}),
            &mut records,
            0,
        );
        assert_eq!(records.len(), 3);
        let invoice = records.iter().find(|v| v["title"] == "INV-42").unwrap();
        assert_eq!(invoice["fields"]["TotalAmt"], "300");
        assert_eq!(invoice["lines"][0]["quantity"], 2);
        let issue = records
            .iter()
            .find(|v| v["title"] == "Review launch")
            .unwrap();
        assert_eq!(issue["fields"]["status"], "In progress");
        assert_eq!(issue["fields"]["assignee"], "Casey");
    }
    #[test]
    fn received_emails_decode_gmail_and_outlook_without_rendering_active_content() {
        let mut records = Vec::new();
        extract(
            &json!({"messages":[{"id":"mail-1","payload":{"mimeType":"multipart/alternative","headers":[{"name":"Subject","value":"Release review"},{"name":"From","value":"Casey <casey@example.invalid>"},{"name":"To","value":"jordan@example.invalid"}],"parts":[{"mimeType":"text/plain","body":{"data":"UmVhZHkgZm9yIHJldmlldy4"}}]}}]}),
            &mut records,
            0,
        );
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["email"]["body"]["text"], "Ready for review.");
        assert_eq!(
            records[0]["email"]["from"]["text"],
            "Casey <casey@example.invalid>"
        );
        records.clear();
        extract(
            &json!({"subject":"Budget review","from":{"emailAddress":{"name":"Casey","address":"casey@example.invalid"}},"toRecipients":[{"emailAddress":{"address":"jordan@example.invalid"}}],"body":{"contentType":"HTML","content":"<p>Please review.</p>"}}),
            &mut records,
            0,
        );
        assert_eq!(records[0]["email"]["body"]["key"], "body_html");
        assert_eq!(records[0]["email"]["to"]["text"], "jordan@example.invalid");
    }
    #[test]
    fn saved_cards_and_quotes_transfer_without_sending_permissions_and_old_packages_import() {
        let (app, _, run, args, id) = fixture();
        let rev = pending(&app, &run, &args);
        update(
            &app,
            &id,
            &json!({"action":"approve","revision":rev,"choice":"always_allow_email"}),
        )
        .unwrap();
        set_status(&app.db, &id, "ready").unwrap();
        dispatch(&app.db, &run, &args).unwrap();
        complete(&app.db, &id, &json!({"id":"fixture-receipt"}), false).unwrap();
        app.db.finish(&run.id, "completed", "Sent", " ").unwrap();
        let card = app
            .db
            .chat_messages(&run.chat_id)
            .unwrap()
            .into_iter()
            .find(|m| m["kind"] == "connector_artifact")
            .unwrap();
        let quote = crate::message_actions::quoted_message(
            &app.db.0.lock().unwrap(),
            &run.chat_id,
            card["seq"].as_i64().unwrap(),
        )
        .unwrap();
        assert!(quote["text"].as_str().unwrap().contains("Original body"));
        assert!(quote["text"].as_str().unwrap().contains("completed"));
        let package = app.db.prepare_transfer(&db::id(), "Cards fixture").unwrap();
        let target = Db::open(":memory:").unwrap();
        target.import_transfer(&package).unwrap();
        assert_eq!(
            record(&target.0.lock().unwrap(), &id).unwrap()["status"],
            "completed"
        );
        assert!(package["tables"].get("connector_action_grants").is_none());
        assert_eq!(
            target
                .0
                .lock()
                .unwrap()
                .query_row("SELECT COUNT(*) FROM connector_action_grants", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
        let source = Db::open(":memory:").unwrap();
        let mut old = source.prepare_transfer(&db::id(), "Old format").unwrap();
        old["tables"]
            .as_object_mut()
            .unwrap()
            .remove("connector_artifacts");
        Db::open(":memory:").unwrap().import_transfer(&old).unwrap();
    }
    #[test]
    fn editing_rejects_header_injection_unknown_fields_and_send_classification_is_exact() {
        let (app, _, _, args, _) = fixture();
        drop(app);
        assert!(
            apply_email_edit(
                input(&args),
                &json!({"to":"ok@example.invalid\nBcc: bad@example.invalid"})
            )
            .is_err()
        );
        assert!(apply_email_edit(input(&args), &json!({"thread_id":"different"})).is_err());
        assert!(apply_email_edit(input(&args), &json!({"from":"spoof@example.invalid"})).is_err());
        assert!(email_send(&args));
        let mut a = args.clone();
        a["tool_name"] = json!("mcp__claude_ai_Gmail__get_send_email_settings");
        assert!(!email_send(&a));
        a["tool_name"] = json!("mcp__claude_ai_Gmail__send_email_and_delete_everything");
        assert!(!email_send(&a));
    }
}

#[cfg(test)]
mod task_anchor_tests {
    use super::*;
    #[test]
    fn completed_call_anchor_is_server_snapshot_not_model_input_and_survives_reload() {
        let root=std::env::temp_dir().join(format!("kindred-call-anchor-{}",db::id()));std::fs::create_dir_all(&root).unwrap();let path=root.join("kindred.db");let database=Db::open(path.to_str().unwrap()).unwrap();let bot=crate::tests::bot(&database,"codex");database.queue(&bot.id,"Read tracker",0).unwrap();let run=database.claim_bot(&bot.id).unwrap().unwrap();database.event(&run.id,"assistant",json!({"text":"Reading tracker","phase":"commentary"})).unwrap();
        let seq=database.chat_messages(&run.chat_id).unwrap().iter().find(|m|m["progress"].is_object()).unwrap()["seq"].as_i64().unwrap();
        let id=create(&database,&run,&json!({"toolkit":"googledrive","tool_slug":"read_record","input":{"id":"synthetic"},"progress_message_seq":9999})).unwrap();complete(&database,&id,&json!({"text":"Synthetic read complete"}),false).unwrap();let saved=record(&database.0.lock().unwrap(),&id).unwrap();
        let messages=database.chat_messages(&run.chat_id).unwrap();
        assert!(messages.iter().any(|m|m["seq"]==seq&&m["text"]=="Reading tracker"),"Written progress retains its own timeline identity");
        let seq=messages.iter().find(|m|m["kind"]=="task_progress").unwrap()["seq"].as_i64().unwrap();
        assert_eq!(saved["progress_message_seq"],seq);assert_ne!(seq,9999);drop(database);
        let database=Db::open(path.to_str().unwrap()).unwrap();assert_eq!(record(&database.0.lock().unwrap(),&id).unwrap()["progress_message_seq"],seq);drop(database);std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn silent_connector_anchor_uses_server_progress_mode_not_input() {
        for mode in ["summaries", "calm"] {
            let app = crate::tests::app();
            let mut bot = crate::tests::bot(&app.db, "codex");
            bot.profile.progress_updates = mode.into();
            app.db.save_bot(&bot).unwrap();
            app.db.queue(&bot.id, "No narration", 0).unwrap();
            let run = app.db.claim_bot(&bot.id).unwrap().unwrap();
            let id = create(&app.db, &run, &json!({
                "toolkit":"googledrive", "tool_slug":"read_record",
                "input":{"progress_message_seq":12}, "progress_message_seq":9999
            })).unwrap();
            let saved = record(&app.db.0.lock().unwrap(), &id).unwrap();
            let messages = app.db.chat_messages(&run.chat_id).unwrap();
            let markers: Vec<_> = messages.iter()
                .filter(|message| message["kind"] == "task_progress")
                .collect();
            if mode == "summaries" {
                assert_eq!(markers.len(), 1);
                assert_eq!(saved["progress_message_seq"], markers[0]["seq"]);
                assert_ne!(saved["progress_message_seq"], 12);
                assert_ne!(saved["progress_message_seq"], 9999);
            } else {
                assert!(markers.is_empty());
                assert_eq!(saved["progress_message_seq"], 0);
            }
        }
    }
}
