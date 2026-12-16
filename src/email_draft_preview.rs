//! Recover a remote draft's review from connector receipts in this task.
//! These fields are display-only: the provider still receives the original draft ID.
use anyhow::Result;
use rusqlite::{Connection, params};
use serde_json::{Value, json};

pub fn reference(input: &Value) -> Option<&str> {
    ["draftId", "draft_id"]
        .iter()
        .find_map(|k| input[*k].as_str().filter(|s| !s.is_empty()))
}

fn addresses(v: &Value) -> Option<String> {
    if let Some(s) = v.as_str() {
        return Some(s.to_owned());
    }
    if let Some(a) = v.as_array() {
        return a
            .iter()
            .map(addresses)
            .collect::<Option<Vec<_>>>()
            .map(|v| v.join(", "));
    }
    let v = v.get("emailAddress").unwrap_or(v);
    v["address"]
        .as_str()
        .or_else(|| v["email"].as_str())
        .map(str::to_owned)
}

pub const ATTACHMENT_KEYS: &[&str] = &[
    "attachments",
    "attachment",
    "attachment_ids",
    "attachmentIds",
    "attachment_id",
    "attachmentId",
];

fn label<'a>(v: &'a Value, names: &[&str]) -> Option<&'a str> {
    names
        .iter()
        .filter_map(|k| v[*k].as_str())
        .map(str::trim)
        .find(|s| !s.is_empty() && s.len() <= 4096 && !s.to_ascii_lowercase().starts_with("data:"))
}

fn header<'a>(v: &'a Value, name: &str) -> Option<&'a str> {
    let headers = &v["headers"];
    if let Some(map) = headers.as_object() {
        return map
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))?
            .1
            .as_str();
    }
    headers.as_array()?.iter().find_map(|h| {
        h["name"]
            .as_str()?
            .eq_ignore_ascii_case(name)
            .then(|| h["value"].as_str())
            .flatten()
    })
}

fn parameter<'a>(s: &'a str, key: &str) -> Option<&'a str> {
    s.split(';').skip(1).find_map(|part| {
        let (k, v) = part.trim().split_once('=')?;
        let v = v.trim().trim_matches('"');
        (k.trim().eq_ignore_ascii_case(key) && !v.is_empty() && v.len() <= 1024).then_some(v)
    })
}

// Only bounded scalar metadata can enter a preview. Never clone a whole provider
// field such as a Graph fileAttachment, a Gmail MIME body or a download URL.
fn metadata(v: &Value) -> Value {
    let mut out = json!({});
    for (key, aliases) in [
        ("id", &["id", "attachmentId", "attachment_id"][..]),
        ("file_id", &["file_id", "fileId"][..]),
        ("artifact_id", &["artifact_id", "artifactId"][..]),
        ("filename", &["filename", "fileName", "file_name"][..]),
        ("name", &["name"][..]),
        ("mimeType", &["mimeType", "mime_type", "mimetype"][..]),
        ("contentType", &["contentType", "content_type"][..]),
    ] {
        if let Some(s) = label(v, aliases) {
            out[key] = json!(s);
        } else if key == "id" || key.ends_with("_id") {
            if let Some(n) = v[key].as_u64() {
                out[key] = json!(n);
            }
        }
    }
    if out["id"].is_null() {
        if let Some(id) = label(&v["body"], &["attachmentId", "attachment_id"]) {
            out["id"] = json!(id);
        }
    }
    if let Some(n) = ["size", "sizeBytes", "size_bytes", "file_size", "fileSize"]
        .iter()
        .map(|k| &v[*k])
        .chain([&v["body"]["size"]])
        .find_map(|n| n.as_u64().or_else(|| n.as_str()?.parse::<u64>().ok()))
    {
        out["size"] = json!(n);
    }
    let disposition = label(
        v,
        &["disposition", "contentDisposition", "content_disposition"],
    )
    .or_else(|| header(v, "content-disposition"))
    .unwrap_or("");
    let role = disposition
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if matches!(role.as_str(), "inline" | "attachment") {
        out["disposition"] = json!(role);
    }
    let content_type = header(v, "content-type").unwrap_or("");
    if out["filename"].is_null() && out["name"].is_null() {
        if let Some(name) =
            parameter(disposition, "filename").or_else(|| parameter(content_type, "name"))
        {
            out["filename"] = json!(name);
        }
    }
    if out["mimeType"].is_null() && out["contentType"].is_null() {
        let mime = content_type.split(';').next().unwrap_or("").trim();
        if !mime.is_empty() && mime.len() <= 256 {
            out["mimeType"] = json!(mime);
        }
    }
    if let Some(id) = label(v, &["contentId", "contentID", "content_id", "cid"])
        .or_else(|| header(v, "content-id"))
        .map(|s| s.trim().trim_matches(['<', '>']))
        .filter(|s| !s.is_empty() && s.len() <= 1024)
    {
        out["contentId"] = json!(id);
    }
    if let Some(flag) = ["isInline", "is_inline", "inline"]
        .iter()
        .find_map(|k| v[*k].as_bool())
    {
        out["isInline"] = json!(flag);
    } else if role == "inline" {
        out["isInline"] = json!(true);
    }
    out
}

pub fn attachment(v: &Value) -> Value {
    if v.is_object() {
        return metadata(v);
    }
    if let Some(id) = v.as_u64() {
        return json!({"id":id});
    }
    let Some(s) = v.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
        return json!({});
    };
    // A plain string may be either a filename or an opaque reference. Keep
    // the latter distinct for the approval digest without exposing its value.
    if s.len() <= 512
        && !s.contains(['/', '\\', ':', '?', '#'])
        && s.rsplit_once('.').is_some_and(|(stem, ext)| {
            !stem.is_empty()
                && (1..=12).contains(&ext.len())
                && ext.chars().all(|c| c.is_ascii_alphanumeric())
        })
    {
        return json!({"filename":s});
    }
    let digest = ring::digest::digest(&ring::digest::SHA256, s.as_bytes());
    let id = digest
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    json!({"id":format!("sha256:{id}")})
}

fn flat(key: &str, value: &Value) -> Vec<Value> {
    let rows = value
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_else(|| std::slice::from_ref(value));
    rows.iter()
        .filter(|row| {
            row.is_object() || row.is_u64() || row.as_str().is_some_and(|s| !s.trim().is_empty())
        })
        .map(|item| {
            if !matches!(key, "attachments" | "attachment") {
                if let Some(s) = item
                    .as_str()
                    .map(str::trim)
                    .filter(|s| s.len() <= 4096 && !s.contains(':'))
                {
                    return json!({"id":s});
                }
            }
            attachment(item)
        })
        .collect()
}

fn mime_parts(part: &Value, depth: usize, out: &mut Vec<Value>) {
    if depth > 16 || !part.is_object() {
        return;
    }
    let row = metadata(part);
    let mime = row["mimeType"]
        .as_str()
        .or_else(|| row["contentType"].as_str())
        .unwrap_or("");
    let mime = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    let text =
        matches!(mime.as_str(), "text/plain" | "text/html") || mime.starts_with("multipart/");
    if row["filename"].is_string()
        || row["name"].is_string()
        || row["disposition"] == "attachment"
        || (!text
            && (row["id"].is_string() || row["contentId"].is_string() || row["isInline"] == true))
    {
        out.push(row);
        // An attached message is one file. Its contents belong to that file.
        return;
    }
    for child in part["parts"].as_array().into_iter().flatten() {
        mime_parts(child, depth + 1, out);
    }
}

/// Normalize only this message. Walking arbitrary JSON would import quoted or
/// neighboring messages' attachments into a reply.
pub fn attachments(v: &Value) -> Vec<Value> {
    let mut rows: Vec<Value> = Vec::new();
    let mut parts = Vec::new();
    for message in [v, &v["message"]] {
        if !message.is_object() {
            continue;
        }
        for &key in ATTACHMENT_KEYS {
            if let Some(value) = message.get(key) {
                rows.extend(flat(key, value));
            }
        }
        mime_parts(&message["payload"], 0, &mut parts);
    }
    // Merge a flat summary with its MIME entry by stable ID, once per
    // occurrence. Two copies of the same file still count as two attachments.
    if !parts.is_empty() {
        let mut by_id = std::collections::HashMap::<String, Vec<usize>>::new();
        for (index, row) in rows.iter().enumerate().rev() {
            if let Some(id) = row["id"].as_str() {
                by_id.entry(id.to_owned()).or_default().push(index);
            }
        }
        for part in parts {
            let index = part["id"].as_str().and_then(|id| by_id.get_mut(id)?.pop());
            if let Some(index) = index {
                rows[index]
                    .as_object_mut()
                    .unwrap()
                    .extend(part.as_object().unwrap().clone());
            } else {
                rows.push(part);
            }
        }
    }
    rows
}

/// Do not use a snippet/bodyPreview as the message being approved.
fn full_email(envelope: &Value) -> Option<Value> {
    let v = envelope
        .get("message")
        .filter(|v| v.is_object())
        .unwrap_or(envelope);
    let mut out = serde_json::Map::new();
    for (name, keys) in [
        ("to", &["to", "toRecipients", "recipients"][..]),
        ("cc", &["cc", "ccRecipients"][..]),
        ("bcc", &["bcc", "bccRecipients"][..]),
        ("from", &["from", "sender"][..]),
    ] {
        if let Some(s) = keys.iter().find_map(|k| v.get(*k).and_then(addresses)) {
            out.insert(name.into(), json!(s));
        }
    }
    if let Some(s) = v["subject"].as_str() {
        out.insert("subject".into(), json!(s));
    }
    let body = [
        "plaintextBody",
        "body_text",
        "textBody",
        "body",
        "htmlBody",
        "body_html",
        "html_body",
    ]
    .iter()
    .find_map(|k| {
        v[*k]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .map(|s| (*k, s))
    })
    .or_else(|| {
        v["body"]["content"].as_str().map(|s| {
            (
                if v["body"]["contentType"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("html"))
                {
                    "htmlBody"
                } else {
                    "body"
                },
                s,
            )
        })
    })?;
    if body.1.len() > 100_000 {
        return None;
    }
    out.insert(
        if body.0.to_ascii_lowercase().contains("html") {
            "body_html"
        } else {
            "body"
        }
        .into(),
        json!(body.1),
    );
    let mut fields = crate::connector_artifacts::email_fields(&json!(out));
    if !["to", "cc", "bcc"].iter().any(|k| {
        fields[*k]["text"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
    }) {
        return None;
    }
    // The visible plain-text alternative can be clean while a recipient's
    // mail client renders an HTML variant with an accidental search link.
    if [envelope, &envelope["message"]].iter().any(|message| {
        crate::connector_edits::EMAIL_BODY_KEYS
            .iter()
            .copied()
            .filter_map(|key| message[key].as_str())
            .chain(message["body"]["content"].as_str())
            .any(crate::email_links::needs_review)
    }) {
        fields["search_link_review"] = json!(true);
    }
    let files = attachments(envelope);
    if files.is_empty() && (v["hasAttachments"] == true || v["has_attachments"] == true) {
        fields["has_attachments"] = json!(true);
    }
    if !files.is_empty() || v["attachments"].is_array() || envelope["attachments"].is_array() {
        fields["attachments"] = json!(files);
    }
    for key in ["etag", "@odata.etag", "changeKey", "version", "historyId"] {
        if let Some(version) = v.get(key).filter(|v| v.is_string() || v.is_number()) {
            fields["provider_version"] = json!({"field":key,"value":version});
            break;
        }
    }
    Some(fields)
}

fn matching(value: &Value, id: &str, depth: usize) -> Option<Value> {
    if depth > 5 {
        return None;
    }
    if value["id"] == id || value["draftId"] == id || value["draft_id"] == id {
        if let Some(email) = full_email(value) {
            return Some(email);
        }
    }
    if let Some(s) = value.as_str().filter(|s| s.len() <= 1_000_000) {
        return serde_json::from_str::<Value>(s)
            .ok()
            .and_then(|v| matching(&v, id, depth + 1));
    }
    if let Some(items) = value.as_array() {
        return items
            .iter()
            .take(100)
            .find_map(|v| matching(v, id, depth + 1));
    }
    ["draft", "drafts", "data", "result", "content", "text"]
        .iter()
        .find_map(|k| value.get(*k).and_then(|v| matching(v, id, depth + 1)))
}

pub fn resolve(c: &Connection, run: &str, args: &Value) -> Result<Option<Value>> {
    let Some(id) = reference(crate::connector_artifacts::input(args)) else {
        return Ok(None);
    };
    // Every receipt must belong to the same task AND verified provider account
    // and connection. Never infer ownership from a subject or an email address.
    let scope: Vec<&str> = ["origin", "account_key", "connector_key"]
        .iter()
        .map(|k| args[*k].as_str().unwrap_or(""))
        .collect();
    if scope.iter().any(|s| s.is_empty()) {
        return Ok(None);
    }
    let mut stmt = c.prepare("SELECT seq,body FROM events WHERE run_id=? AND kind IN ('tool_result','connector_preview_result') AND json_valid(body) AND json_extract(body,'$.args.origin')=? AND json_extract(body,'$.args.account_key')=? AND json_extract(body,'$.args.connector_key')=? ORDER BY seq DESC LIMIT 128")?;
    let mut rows = stmt
        .query_map(params![run, scope[0], scope[1], scope[2]], |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    rows.reverse();
    let mut preview: Option<Value> = None;
    for (seq, raw) in rows {
        let event: Value = serde_json::from_str(&raw)?;
        let input = crate::connector_artifacts::input(&event["args"]);
        let targeted = reference(input) == Some(id);
        let tool = crate::connector_artifacts::tool_name(&event["args"])
            .split("__")
            .last()
            .unwrap_or("")
            .to_ascii_lowercase()
            .replace('_', "");
        if event["failed"] == true {
            if targeted {
                preview = None;
            }
            continue;
        }
        let patch = targeted && tool.contains("update") && tool.contains("draft");
        if let Some(mut email) = matching(&event["text"], id, 0) {
            // Some update tools echo recipients and body, omitting the files
            // supplied in the same operation. A returned list takes precedence.
            if patch && email.get("attachments").is_none() && input["attachments"].is_array() {
                email["attachments"] = json!(attachments(input));
            }
            preview = Some(json!({"email":email,"source_event_seq":seq}));
        } else if patch {
            // A successful attachment-only patch does not erase a full body read.
            // Unknown patches require a new read, rather than a guessed preview.
            let known = input["attachments"].is_array()
                && input.as_object().is_some_and(|m| {
                    m.keys()
                        .all(|k| matches!(k.as_str(), "draftId" | "draft_id" | "attachments"))
                });
            if !known {
                preview = None;
                continue;
            }
            if let Some(p) = preview.as_mut() {
                p["email"]["attachments"] = json!(attachments(input));
                // The previous ETag predates this mutation.
                if let Some(fields) = p["email"].as_object_mut() {
                    fields.remove("provider_version");
                    fields.remove("has_attachments");
                }
                p["source_event_seq"] = json!(seq);
            }
        } else if targeted && !tool.starts_with("get") && !tool.starts_with("read") {
            preview = None;
        }
    }
    if let Some(p) = preview.as_mut() {
        if let Some(fields) = p["email"].as_object_mut() {
            for field in fields.values_mut().filter(|v| v.is_object()) {
                field["editable"] = json!(false);
            }
        }
    }
    Ok(preview)
}

pub fn contract(preview: &Value, args: &Value) -> Value {
    let content = json!({"draft_id":reference(crate::connector_artifacts::input(args)),
        "origin":args["origin"],"account_key":args["account_key"],"connector_key":args["connector_key"],
        "email":preview["email"]});
    let digest = ring::digest::digest(&ring::digest::SHA256, content.to_string().as_bytes());
    json!({"version":1,"digest":digest.as_ref().iter().map(|b|format!("{b:02x}")).collect::<String>(),
        "content":content,"source_event_seq":preview["source_event_seq"],
        "recipient_provenance":"same-account full draft receipt",
        "remote_validation":if args["remote_precondition"].is_object(){"provider If-Match bound to reviewed ETag"}else{"receipt-bound; external atomic compare-and-send unavailable"}})
}

/// Freeze the reviewed evidence durably. A later receipt cannot silently replace
/// what was approved, including after restart or a provider-side draft edit.
pub fn pin(c: &Connection, id: &str, run: &str, args: &Value) -> Result<()> {
    if !crate::connector_artifacts::email_send(args) { return Ok(()); }
    if let Some(preview) = resolve(c, run, args)? {
        c.execute("UPDATE connector_artifacts SET body=json_set(body,'$.draft_contract',json(?)) WHERE id=? AND json_extract(body,'$.draft_contract') IS NULL",
            params![contract(&preview,args).to_string(),id])?;
    }
    Ok(())
}

/// Bind an ETag only when the live tool schema advertises an If-Match input.
/// Never invent unsupported provider arguments or equate historyId with ETag.
pub fn bind_precondition(c: &Connection, run: &str, args: &mut Value, schema: &Value) -> Result<()> {
    if !crate::connector_artifacts::email_send(args) || reference(crate::connector_artifacts::input(args)).is_none() {
        return Ok(());
    }
    let properties = schema.get("properties").unwrap_or(schema);
    let Some(field) = ["if_match", "ifMatch"].into_iter().find(|key| properties[*key]["type"] == "string") else { return Ok(()); };
    let preview = resolve(c,run,args)?.ok_or_else(||anyhow::anyhow!("Read the complete remote draft, including its ETag, before requesting this conditional send. Nothing was sent."))?;
    let version = &preview["email"]["provider_version"];
    anyhow::ensure!(matches!(version["field"].as_str(),Some("etag"|"@odata.etag")), "Read this draft's current ETag before requesting this conditional send. Nothing was sent.");
    let value = version["value"].as_str().filter(|s|!s.is_empty() && *s!="*").ok_or_else(||anyhow::anyhow!("The remote draft has no usable ETag. Nothing was sent."))?;
    let input = crate::connector_artifacts::input(args);
    anyhow::ensure!(input.get(field).is_none_or(|v|v==value), "The draft version changed. Read the draft again before sending.");
    let key = if args["arguments"].is_object() {"arguments"} else {"input"};
    args[key][field] = json!(value);
    args["remote_precondition"] = json!({"field":field,"value":value});
    Ok(())
}

/// Retain provider-neutral draft evidence without attachment contents.
pub fn save_result(c: &Connection, card: &Value, result: &Value, failed: bool) -> Result<()> {
    if card["kind"] != "email"
        || !card["tool"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("draft")
    {
        return Ok(());
    }
    fn safe(v: &Value, depth: usize, decode_envelope: bool) -> Value {
        if depth > 8 {
            return Value::Null;
        }
        match v {
            Value::Object(o) => Value::Object(
                o.iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            if ATTACHMENT_KEYS.contains(&k.as_str()) {
                                let rows = flat(k, v);
                                if v.is_array() {
                                    json!(rows)
                                } else {
                                    rows.into_iter().next().unwrap_or(Value::Null)
                                }
                            } else if k == "payload" && v.is_object() {
                                // Keep MIME metadata even when the original tree
                                // was too deep for the generic envelope walker.
                                let mut rows = Vec::new();
                                mime_parts(v, 0, &mut rows);
                                json!({"parts":rows})
                            } else if k == "raw" {
                                Value::Null
                            } else {
                                safe(v, depth + 1, k == "text")
                            },
                        )
                    })
                    .collect(),
            ),
            Value::Array(a) => json!(
                a.iter()
                    .take(100)
                    .map(|v| safe(v, depth + 1, false))
                    .collect::<Vec<_>>()
            ),
            Value::String(s) if decode_envelope => serde_json::from_str::<Value>(s)
                .ok()
                .filter(|v| v.is_object() || v.is_array())
                .map(|v| safe(&v, depth + 1, false))
                .unwrap_or_else(|| v.clone()),
            _ => v.clone(),
        }
    }
    let mut args = card["review_scope"].clone();
    if !args.is_object() {
        return Ok(());
    }
    args["tool_name"] = card["tool"].clone();
    args["input"] = safe(&card["input"], 0, false);
    c.execute(
        "INSERT INTO events(run_id,kind,body,created) VALUES(?,'connector_preview_result',?,?)",
        params![
            card["run_id"].as_str(),
            json!({"args":args,"text":safe(result,0,true),"failed":failed}).to_string(),
            crate::db::now()
        ],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch(
            "CREATE TABLE events(seq INTEGER PRIMARY KEY,run_id TEXT,kind TEXT,body TEXT,created INTEGER);",
        )
        .unwrap();
        c
    }
    fn args() -> Value {
        json!({"origin":"claude-account","account_key":"account-a","connector_key":"gmail-a","input":{"draftId":"draft-1"}})
    }
    fn receipt(c: &Connection, input: Value, tool: &str, output: Value, failed: bool) {
        let mut a = args();
        a["input"] = input;
        a["tool_name"] = json!(tool);
        c.execute(
            "INSERT INTO events(run_id,kind,body) VALUES('run','tool_result',?)",
            [json!({"args":a,"failed":failed,"text":output.to_string()}).to_string()],
        )
        .unwrap();
    }
    fn read(c: &Connection) {
        receipt(
            c,
            json!({"draftId":"draft-1"}),
            "get_draft",
            json!({"id":"draft-1","toRecipients":["review@example.invalid"],"subject":"Exact draft","plaintextBody":"Full message","snippet":"Short"}),
            false,
        );
    }

    #[test]
    fn flat_and_graph_attachments_keep_metadata_without_content_or_quoted_mail() {
        let files = attachments(&json!({
            "attachment":{"file_name":"paper.pdf","mime_type":"application/pdf",
                "file_id":"paper-1","size_bytes":"42","content":"PRIVATE"},
            "attachment_ids":["file-2"],
            "message":{"attachments":[{"name":"logo.png","contentType":"image/png",
                "contentId":"<logo@example.invalid>","isInline":true,"contentBytes":"PRIVATE",
                "size":112,"@odata.mediaReadLink":"PRIVATE"}]},
            "thread":{"messages":[{"attachments":[{"filename":"foreign.png"}]}]}
        }));
        assert_eq!(
            files,
            vec![
                json!({"filename":"paper.pdf","mimeType":"application/pdf","file_id":"paper-1","size":42}),
                json!({"id":"file-2"}),
                json!({"name":"logo.png","contentType":"image/png","contentId":"logo@example.invalid","isInline":true,"size":112}),
            ]
        );
        assert_eq!(
            attachment(&json!("scope.pdf")),
            json!({"filename":"scope.pdf"})
        );
        assert_eq!(
            attachment(&json!({"name":{"content":"PRIVATE"},"url":"PRIVATE"})),
            json!({})
        );
        assert_eq!(attachments(&json!({"attachment_ids":["a","a"]})).len(), 2);
        let opaque = attachment(&json!("data:image/png;base64,PRIVATE"));
        assert!(!opaque.to_string().contains("PRIVATE"));
        assert_ne!(opaque, attachment(&json!("data:image/png;base64,OTHER")));
    }

    #[test]
    fn gmail_mime_metadata_survives_saved_preview_without_copying_file_bytes() {
        let c = db();
        let draft = json!({"id":"draft-1","message":{
            "to":["review@example.invalid"],"body":"Full message","raw":"PRIVATE",
            "attachments":[{"attachment_id":"a","filename":"logo.png","data":"PRIVATE"}],
            "payload":{"mimeType":"multipart/mixed","parts":[
                {"mimeType":"text/plain","body":{"data":"PRIVATE"}},
                {"mimeType":"multipart/related","parts":[
                    {"mimeType":"text/html","headers":{"Content-Disposition":"inline"}},
                    {"mimeType":"image/png","headers":[
                        {"name":"content-ID","value":"<logo@example.invalid>"},
                        {"name":"Content-Disposition","value":"Inline; filename=\"logo.png\""}
                    ],"body":{"attachmentId":"a","size":120,"data":"PRIVATE"}}
                ]},
                {"mime_type":"application/pdf","headers":{"content-disposition":"attachment; filename=\"report.pdf\""},
                    "body":{"attachment_id":"b","size":900,"content":"PRIVATE"}}
            ]}
        }});
        let files = attachments(&draft);
        assert_eq!(
            files,
            vec![
                json!({"filename":"logo.png","id":"a","contentId":"logo@example.invalid","isInline":true,
                "disposition":"inline","mimeType":"image/png","size":120}),
                json!({"filename":"report.pdf","id":"b","disposition":"attachment","mimeType":"application/pdf","size":900}),
            ]
        );
        let card = json!({"kind":"email","tool":"get_draft","run_id":"run","review_scope":args(),
            "input":{"draftId":"draft-1","attachment":{"filename":"out.pdf","content":"PRIVATE"}}});
        save_result(
            &c,
            &card,
            &json!({"content":[{"type":"text","text":draft.to_string()}]}),
            false,
        )
        .unwrap();
        let stored: String = c
            .query_row("SELECT body FROM events", [], |r| r.get(0))
            .unwrap();
        assert!(!stored.contains("PRIVATE"));
        let saved = resolve(&c, "run", &args()).unwrap().unwrap();
        assert_eq!(saved["email"]["attachments"], json!(files));
        assert_eq!(saved["email"]["body"]["text"], "Full message");
    }

    #[test]
    fn updated_attachment_metadata_changes_contract_even_when_the_name_is_unchanged() {
        let c = db();
        read(&c);
        let mut digests = Vec::new();
        for id in ["one", "two"] {
            receipt(
                &c,
                json!({"draftId":"draft-1","attachments":[{"file_id":id,"file_name":"updated.pdf","content":"PRIVATE"}]}),
                "update_draft",
                json!({"id":"draft-1","to":["review@example.invalid"],"body":"Complete message"}),
                false,
            );
            let preview = resolve(&c, "run", &args()).unwrap().unwrap();
            assert_eq!(
                preview["email"]["attachments"][0],
                json!({"file_id":id,"filename":"updated.pdf"})
            );
            digests.push(contract(&preview, &args())["digest"].clone());
        }
        assert_ne!(digests[0], digests[1]);
        receipt(
            &c,
            json!({"draftId":"draft-1","attachments":[]}),
            "update_draft",
            json!({"id":"draft-1"}),
            false,
        );
        assert_eq!(
            resolve(&c, "run", &args()).unwrap().unwrap()["email"]["attachments"],
            json!([])
        );
    }

    #[test]
    fn search_in_hidden_body_alternative_requires_review_but_attachment_contents_do_not() {
        let wrapper = "<a href=\"https://www.google.com/search?q=10.0.0.1\">10.0.0.1</a>";
        let mut draft = json!({"message":{"to":["review@example.invalid"],"plaintextBody":"Clean text",
            "htmlBody":wrapper,"attachments":[{"content":wrapper}]}});
        let fields = full_email(&draft).unwrap();
        assert_eq!(fields["body"]["text"], "Clean text");
        assert_eq!(fields["search_link_review"], true);
        draft["message"]["htmlBody"] = json!("<p>Clean HTML</p>");
        assert!(
            full_email(&draft)
                .unwrap()
                .get("search_link_review")
                .is_none()
        );
        draft["message"]["body"] = json!({"content":wrapper,"contentType":"HTML"});
        assert_eq!(full_email(&draft).unwrap()["search_link_review"], true);
    }
    #[test]
    fn read_then_attachment_patch_keeps_complete_review_and_original_reference() {
        let c = db();
        read(&c);
        receipt(
            &c,
            json!({"draftId":"draft-1","attachments":[{"filename":"scope.docx","content":"PRIVATE_BYTES"}]}),
            "update_draft",
            json!({"id":"draft-1"}),
            false,
        );
        let a = args();
        let p = resolve(&c, "run", &a).unwrap().unwrap();
        assert_eq!(p["email"]["body"]["text"], "Full message");
        assert_eq!(p["email"]["body"]["editable"], false);
        assert_eq!(p["email"]["attachments"][0]["filename"], "scope.docx");
        assert!(!p.to_string().contains("PRIVATE_BYTES"));
        assert_eq!(a["input"], json!({"draftId":"draft-1"}));
    }
    #[test]
    fn scope_failures_unknown_patches_and_snippets_cannot_supply_review() {
        let c = db();
        read(&c);
        let mut a = args();
        a["account_key"] = json!("other");
        assert!(resolve(&c, "run", &a).unwrap().is_none());
        assert!(resolve(&c, "other-run", &args()).unwrap().is_none());
        receipt(
            &c,
            json!({"draftId":"draft-1","body":"changed"}),
            "update_draft",
            json!({"id":"draft-1"}),
            false,
        );
        assert!(resolve(&c, "run", &args()).unwrap().is_none());
        read(&c);
        receipt(
            &c,
            json!({"draftId":"draft-1"}),
            "get_draft",
            json!({"error":"timeout"}),
            true,
        );
        assert!(resolve(&c, "run", &args()).unwrap().is_none());
        assert!(
            matching(
                &json!({"id":"draft-1","toRecipients":["a@example.invalid"],"snippet":"Partial"}),
                "draft-1",
                0
            )
            .is_none()
        );
    }
    #[test]
    fn advertised_etag_precondition_is_bound_without_guessing_provider_fields() {
        let c=db();
        let mut a=args();a["connection"]=json!("Gmail");a["tool_name"]=json!("send_message");
        receipt(&c,json!({"draftId":"draft-1"}),"get_draft",json!({"id":"draft-1","to":["review@example.invalid"],"body":"Exact message","etag":"version-1"}),false);
        let schema=json!({"properties":{"draftId":{"type":"string"},"if_match":{"type":"string"}}});
        bind_precondition(&c,"run",&mut a,&schema).unwrap();
        assert_eq!(a["input"]["if_match"],"version-1");
        a["input"]["if_match"]=json!("*");
        assert!(bind_precondition(&c,"run",&mut a,&schema).is_err());
        let mut unsupported=args();unsupported["connection"]=json!("Gmail");unsupported["tool_name"]=json!("send_message");
        bind_precondition(&c,"run",&mut unsupported,&json!({"properties":{"draftId":{"type":"string"}}})).unwrap();
        assert_eq!(unsupported["input"],json!({"draftId":"draft-1"}));
    }
    #[test]
    fn bcc_only_and_html_body_are_complete_but_foreign_drafts_are_not() {
        let value = json!({"id":"draft-1","bccRecipients":[{"emailAddress":{"address":"a@example.invalid"}}],"plaintextBody":"","htmlBody":"<p>Full body</p>"});
        assert_eq!(
            matching(&value, "draft-1", 0).unwrap()["body"]["format"],
            "html"
        );
        assert!(matching(&value, "other", 0).is_none());
    }
}
