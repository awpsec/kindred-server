//! Outgoing connector mail. Prepare generated text once, before showing a
//! review. Never rewrite a saved draft by ID or change an approved input.
use crate::{
    connector_artifacts as cards, connector_edits, email_draft_preview as preview, email_links,
};
use anyhow::{Result, ensure};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub fn outgoing(args: &Value) -> bool {
    if cards::email_send(args) {
        return true;
    }
    if !matches!(
        cards::service(args).as_str(),
        "gmail" | "outlook" | "microsoftoutlook"
    ) || args["read_only"] == true
        || cards::read_only_hint(args)
    {
        return false;
    }
    let tool = cards::tool_name(args)
        .rsplit("__")
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .replace('_', "");
    matches!(
        tool.as_str(),
        "draft" | "draftemail" | "draftreply" | "gmaildraftemail" | "outlookdraftemail"
    ) || tool.contains("draft")
        && [
            "create", "update", "compose", "save", "modify", "patch", "write",
        ]
        .iter()
        .any(|verb| tool.contains(verb))
}

fn items(value: &Value) -> &[Value] {
    match value {
        Value::Array(rows) => rows,
        Value::Null => &[],
        _ => std::slice::from_ref(value),
    }
}

// The order of these descriptors is also the order for revision-bound
// removals. Provider IDs, bytes and arbitrary JSON paths never come from the UI.
fn direct_items(input: &Value) -> impl Iterator<Item = &Value> {
    [input, &input["message"]].into_iter().flat_map(|envelope| {
        preview::ATTACHMENT_KEYS
            .iter()
            .flat_map(move |key| items(&envelope[*key]))
    })
}
fn provider_id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .or_else(|| {
            ["id", "attachmentId", "attachment_id"]
                .iter()
                .find_map(|k| value[*k].as_str())
        })
        .filter(|id| !id.is_empty() && id.len() <= 4096 && !id.contains(':'))
}

// A reply may carry just attachment IDs. Use only unambiguous metadata from
// this task's reads on this exact connection. Freeze it at creation, so a
// subsequent read cannot change a displayed review. Never use hints to delete.
pub fn capture_hints(c: &rusqlite::Connection, run: &str, card: &mut Value) -> Result<()> {
    let scope = &card["review_scope"];
    let [origin, account, connector] =
        ["origin", "account_key", "connector_key"].map(|key| scope[key].as_str().unwrap_or(""));
    if origin.is_empty() || account.is_empty() || connector.is_empty() {
        return Ok(());
    }
    let wanted: BTreeSet<_> = direct_items(&card["input"])
        .filter_map(provider_id)
        .collect();
    if wanted.is_empty() {
        return Ok(());
    }
    let mut stmt = c.prepare(
        "SELECT f.value FROM connector_artifacts a,
           json_each(a.body,'$.records') r, json_each(r.value,'$.email.attachments') f
         WHERE a.run_id=? AND a.status='completed' AND f.type='object'
           AND json_extract(a.body,'$.display_read_only')=1
           AND json_extract(a.body,'$.review_scope.origin')=?
           AND json_extract(a.body,'$.review_scope.account_key')=?
           AND json_extract(a.body,'$.review_scope.connector_key')=?
         LIMIT 512",
    )?;
    let mut hints = serde_json::Map::new();
    let mut rows = stmt.query(rusqlite::params![run, origin, account, connector])?;
    while let Some(row) = rows.next()? {
        let metadata: Value = serde_json::from_str(&row.get::<_, String>(0)?)?;
        let Some(id) = provider_id(&metadata).filter(|id| wanted.contains(id)) else {
            continue;
        };
        let file = preview::attachment(&metadata);
        if let Some(old) = hints.get_mut(id) {
            if *old != file {
                *old = Value::Null;
            }
        } else {
            hints.insert(id.to_owned(), file);
        }
    }
    hints.retain(|_, value| !value.is_null());
    if !hints.is_empty() {
        card["attachment_hints"] = Value::Object(hints);
    }
    Ok(())
}

fn files(input: &Value) -> Vec<Value> {
    direct_items(input).map(preview::attachment).collect()
}

fn remove(input: &mut Value, selected: &BTreeSet<usize>) {
    let mut index = 0;
    let mut keep = || {
        let retain = !selected.contains(&index);
        index += 1;
        retain
    };
    for nested in [false, true] {
        let Some(obj) = (if nested {
            input.get_mut("message")
        } else {
            Some(&mut *input)
        })
        .and_then(Value::as_object_mut) else {
            continue;
        };
        for &key in preview::ATTACHMENT_KEYS {
            match obj.get_mut(key) {
                Some(Value::Array(rows)) => rows.retain(|_| keep()),
                Some(value) if !value.is_null() => {
                    if !keep() {
                        obj.remove(key);
                    }
                }
                _ => {}
            }
        }
    }
}

pub fn edit_files(card: &Value, action: &Value) -> Result<Value> {
    ensure!(
        card["can_remove_attachments"] == true,
        "This email's files must be changed at the source"
    );
    let mut input = card["input"].clone();
    let count = files(&input).len();
    ensure!(count > 0, "No removable attachments on this draft");
    let selected = if action["action"] == "remove_attachments" {
        (0..count).collect()
    } else {
        let indices: Vec<usize> = serde_json::from_value(action["indices"].clone())?;
        let selected: BTreeSet<_> = indices.iter().copied().collect();
        ensure!(
            !selected.is_empty()
                && selected.len() == indices.len()
                && selected.last().unwrap() < &count,
            "Review the current attachments before removing files"
        );
        selected
    };
    remove(&mut input, &selected);
    Ok(input)
}

struct Image {
    name: String,
    signature: bool,
    inline: bool,
    referenced: bool,
}
fn image(file: &Value, body: &str) -> Option<Image> {
    let name = file["filename"]
        .as_str()
        .or_else(|| file["name"].as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let (stem, ext) = name.rsplit_once('.').unwrap_or((&name, ""));
    let mime = file["mimeType"]
        .as_str()
        .or_else(|| file["contentType"].as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !mime.starts_with("image/")
        && !((mime.is_empty() || mime == "application/octet-stream")
            && matches!(ext, "png" | "gif" | "jpg" | "jpeg" | "webp" | "bmp" | "svg"))
    {
        return None;
    }
    let numbered = stem
        .strip_prefix("image")
        .is_some_and(|suffix| suffix.len() == 3 && suffix.bytes().all(|b| b.is_ascii_digit()));
    let logo = stem.split(|c: char| !c.is_alphanumeric()).any(|part| {
        matches!(
            part,
            "signature"
                | "logo"
                | "spacer"
                | "pixel"
                | "linkedin"
                | "facebook"
                | "instagram"
                | "twitter"
        )
    });
    let cid = file["contentId"]
        .as_str()
        .unwrap_or("")
        .to_ascii_lowercase();
    let referenced = (!cid.is_empty() && body.contains(&format!("cid:{cid}")))
        || (!name.is_empty() && body.contains(&name));
    Some(Image {
        name,
        signature: numbered || logo,
        inline: file["isInline"] == true || file["disposition"] == "inline",
        referenced,
    })
}
fn body_text(input: &Value) -> String {
    let mut text = String::new();
    for envelope in [input, &input["message"]] {
        for key in connector_edits::EMAIL_BODY_KEYS.iter().copied() {
            if let Some(value) = envelope[key].as_str() {
                text.push_str(value);
                text.push('\n');
            }
        }
        if let Some(value) = envelope["body"]["content"].as_str() {
            text.push_str(value);
            text.push('\n');
        }
    }
    text.make_ascii_lowercase();
    text
}

pub fn prepare(card: &mut Value, prompt: &str) {
    let tool = card["tool"].as_str().unwrap_or("").to_ascii_lowercase();
    // An existing draft update can be a partial patch. An omitted body does
    // not establish that an image is unused. Do not prune forwards either.
    let request = prompt.to_ascii_lowercase();
    let known_new = card["email_send"] == true || tool.contains("create");
    let input = &mut card["input"];
    let mut changed = email_links::clean_input(input);
    let text = body_text(input);
    if known_new
        && !tool.contains("forward")
        && !connector_edits::opaque_email(input)
        && !text.trim().is_empty()
        && !request.split(|c: char| !c.is_alphanumeric()).any(|w| {
            matches!(
                w,
                "logo"
                    | "logos"
                    | "signature"
                    | "signatures"
                    | "image"
                    | "images"
                    | "picture"
                    | "pictures"
                    | "attachment"
                    | "photo"
                    | "photos"
                    | "attachments"
                    | "forward"
            )
        })
    {
        let mut excluded = BTreeSet::new();
        for (index, file) in files(input).iter().enumerate() {
            if let Some(img) = image(file, &text) {
                // A filename or a .png extension alone never drops a file.
                if img.signature
                    && img.inline
                    && (!text.contains("cid:") || file["contentId"].is_string())
                    && !img.referenced
                    && !request.contains(&img.name)
                    && file["disposition"] != "attachment"
                    && file["isInline"] != false
                {
                    excluded.insert(index);
                }
            }
        }
        if !excluded.is_empty() {
            remove(input, &excluded);
            changed = true;
            card["skipped_inline_images"] = json!(excluded.len());
        }
    }
    if changed {
        card["original_input"] = card["input"].clone();
        card["email_prepared"] = json!(true);
    }
}

// Existing drafts stay immutable. Surface suspicious files and search links
// and require a real decision, even on connections with automatic sending.
pub fn describe(card: &mut Value) {
    let remote = card["remote_draft_preview"] == true || card["draft_contract_changed"] == true;
    let input = &card["input"];
    let mut rows = if remote {
        card["email"]["attachments"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    } else {
        files(input)
    };
    if !remote && card["attachment_hints"].is_object() {
        for (row, item) in rows.iter_mut().zip(direct_items(input)) {
            if row["filename"].is_string() || row["name"].is_string() {
                continue;
            }
            if let Some(hint) =
                provider_id(item).and_then(|id| card["attachment_hints"][id].as_object())
            {
                for (key, value) in hint {
                    if row.get(key).is_none() {
                        row[key] = value.clone();
                    }
                }
            }
        }
    }
    let body = if rows.is_empty() && !remote {
        String::new()
    } else if remote {
        card["email"]["body"]["text"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
    } else {
        body_text(input)
    };
    let search =
        remote && (card["email"]["search_link_review"] == true || email_links::needs_review(&body));
    let editable =
        !remote && !connector_edits::opaque_email(input) && !connector_edits::read_only(card);
    let mut suspicious = false;
    let mut unnamed = 0;
    let mut images = 0;
    for row in &mut rows {
        if row["filename"].is_null() && row["name"].is_null() {
            unnamed += 1;
        }
        if let Some(img) = image(row, &body) {
            if img.referenced {
                continue;
            }
            images += 1;
            if img.inline || img.signature || row["contentId"].is_string() {
                row["suspected_inline"] = json!(true);
                suspicious = true;
            }
        }
    }
    if !rows.is_empty() {
        card["email"]["attachments"] = json!(rows);
    }
    card["can_remove_attachments"] = json!(editable);
    card["attachment_review"] = json!(
        suspicious || images >= 3 || unnamed >= 3 || card["email"]["has_attachments"] == true
    );
    card["search_link_review"] = json!(search);
}

pub fn requires_review(card: &Value) -> bool {
    card["attachment_review"] == true || card["search_link_review"] == true
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preserve_live_inline_images_named_files_and_ordinary_photos() {
        let file = json!({"filename":"image001.png","isInline":true,"contentId":"logo-id"});
        for (body, request, tool) in [
            ("<img src='cid:logo-id'>", "Send it", "reply"),
            ("New body", "Include image001.png", "send"),
            ("New body", "Send my logo", "send"),
            ("New body", "Send it", "forward"),
            ("New body", "Save", "update_draft"),
        ] {
            let mut card = json!({"email_send":tool!="update_draft","tool":tool,"input":{"body":body,"attachments":[file,{"name":"photo.png"}]}});
            let original = card.clone();
            prepare(&mut card, request);
            assert_eq!(card, original);
            card["email"] = json!({});
            describe(&mut card);
            assert_eq!(card["attachment_review"], !body.contains("cid:"));
        }
    }
    #[test]
    fn protect_live_cids_while_removing_stale_images_in_the_same_reply() {
        let mut card = json!({"tool":"reply","email_send":true,"input":{
            "htmlBody":"<img src='cid:keep'>",
            "attachments":[
                {"filename":"image001.png","contentId":"keep","isInline":true},
                {"filename":"image002.png","contentId":"unused","isInline":true},
                {"filename":"image003.png","disposition":"attachment"},
                {"filename":"notes.pdf"}
            ]
        }});
        prepare(&mut card, "Reply with the notes");
        assert_eq!(card["skipped_inline_images"], 1);
        assert_eq!(card["input"]["attachments"][0]["contentId"], "keep");
        assert_eq!(card["input"]["attachments"][1]["filename"], "image003.png");
        assert_eq!(card["input"]["attachments"][2]["filename"], "notes.pdf");
    }

    #[test]
    fn exact_file_selection_across_singular_plural_and_graph_preserves_all_other_fields() {
        let mut card = json!({"input":{"attachment":{"name":"keep.png"},"attachment_ids":["first","second"],"message":{"attachments":[{"name":"a.pdf"},{"name":"b.pdf"}],"subject":"same"}},"email":{}});
        describe(&mut card);
        let next = edit_files(
            &card,
            &json!({"action":"remove_selected_attachments","indices":[0,2,3]}),
        )
        .unwrap();
        assert_eq!(
            next,
            json!({"attachment_ids":["first"],"message":{"attachments":[{"name":"b.pdf"}],"subject":"same"}})
        );
    }
    #[test]
    fn draft_writes_are_eligible_but_no_reads_or_unrelated_connectors() {
        for tool in [
            "GMAIL_CREATE_EMAIL_DRAFT",
            "mcp__gmail__update_draft",
            "createDraft",
            "send_email",
            "reply_all",
        ] {
            assert!(outgoing(&json!({"connection":"Gmail","tool_name":tool})));
        }
        for tool in [
            "get_draft",
            "search_drafts",
            "GMAIL_DELETE_DRAFT",
            "read_message",
        ] {
            assert!(!outgoing(&json!({"connection":"Gmail","tool_name":tool})));
        }
        assert!(!outgoing(
            &json!({"connection":"Slack","tool_name":"create_draft"})
        ));
    }
}
