//! Conservative draft transforms. Only existing, recognized fields are editable.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

pub fn extend_email_fields(value: &Value, mut fields: Value) -> Value {
    // Microsoft Graph message/sendMail JSON. MIME and unfamiliar recipient
    // objects retain their original input and are never rewritten.
    let (message, prefix) = if value["message"].is_object() {
        (&value["message"], "/message")
    } else {
        (value, "")
    };
    for (label, key) in [
        ("to", "toRecipients"),
        ("cc", "ccRecipients"),
        ("bcc", "bccRecipients"),
    ] {
        if fields.get(label).is_some() {
            continue;
        }
        if let Some(rows) = message[key].as_array() {
            let exact = rows.iter().all(|row| {
                row.as_object().is_some_and(|o| o.len() == 1)
                    && row["emailAddress"].as_object().is_some_and(|o| {
                        o.keys().all(|k| matches!(k.as_str(), "address" | "name"))
                            && o.get("address").is_some_and(Value::is_string)
                            && o.get("name").is_none_or(Value::is_string)
                    })
            });
            if exact {
                let text = rows
                    .iter()
                    .filter_map(|r| {
                        let address = r["emailAddress"]["address"].as_str()?;
                        let name = r["emailAddress"]["name"].as_str().unwrap_or("");
                        Some(if name.is_empty() {
                            address.to_owned()
                        } else {
                            format!(
                                "\"{}\" <{}>",
                                name.replace('\\', "\\\\").replace('\"', "\\\""),
                                address
                            )
                        })
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                fields[label] = json!({"key":format!("{prefix}/{key}"),"text":text,"array":true,"encoding":"graph_recipients","editable":true});
            }
        }
    }
    if fields.get("subject").is_none() {
        if let Some(text) = message["subject"].as_str() {
            fields["subject"] =
                json!({"key":format!("{prefix}/subject"),"text":text,"editable":true});
        }
    }
    if fields.get("body").is_none() {
        if let (Some(text), Some(format)) = (
            message["body"]["content"].as_str(),
            message["body"]["contentType"].as_str(),
        ) {
            if matches!(format.to_ascii_lowercase().as_str(), "html" | "text") {
                fields["body"] = json!({"key":format!("{prefix}/body/content"),"text":text,"format":format.to_ascii_lowercase(),"editable":true});
            }
        }
    }
    if fields.get("from").is_none() {
        if let Some(address) = message["from"]["emailAddress"]["address"].as_str() {
            fields["from"] = json!({"key":format!("{prefix}/from/emailAddress/address"),"text":address,"editable":false});
        }
    }
    // Composio Gmail uses one primary address plus an array of additional To
    // recipients. Present them as one field and write both keys together.
    if fields["to"]["key"] == "recipient_email" {
        let extras = value.get("extra_recipients");
        if extras.is_none_or(|v| {
            v.is_null() || v.as_array().is_some_and(|a| a.iter().all(Value::is_string))
        }) {
            let mut addresses = vec![fields["to"]["text"].as_str().unwrap_or("").to_owned()];
            if let Some(rows) = extras.and_then(Value::as_array) {
                addresses.extend(rows.iter().filter_map(Value::as_str).map(str::to_owned));
            }
            fields["to"]["text"] = json!(
                addresses
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            fields["to"]["encoding"] = json!("primary_and_extra_recipients");
        } else {
            // Preserve unfamiliar recipient objects instead of losing them on save.
            fields["to"]["editable"] = json!(false);
        }
    }
    // Only add absent optional fields for recognized envelopes. Do not guess
    // field names for arbitrary provider tools or MIME/draft-ID inputs.
    if fields["to"]["editable"] == true {
        let to = fields["to"]["key"].as_str().unwrap_or("").to_owned();
        let optional = match to.as_str() {
            "to" | "recipient_email" => Some([("cc", "cc"), ("bcc", "bcc")]),
            "to_addresses" => Some([("cc", "cc_addresses"), ("bcc", "bcc_addresses")]),
            "/message/toRecipients" => Some([
                ("cc", "/message/ccRecipients"),
                ("bcc", "/message/bccRecipients"),
            ]),
            "/toRecipients" => Some([("cc", "/ccRecipients"), ("bcc", "/bccRecipients")]),
            _ => None,
        };
        if let Some(optional) = optional {
            for (label, key) in optional {
                let exists = if key.starts_with('/') {
                    value.pointer(key).is_some_and(|v| !v.is_null())
                } else {
                    value.get(key).is_some_and(|v| !v.is_null())
                };
                if !exists && fields.get(label).is_none() {
                    let graph = key.ends_with("Recipients");
                    fields[label] = json!({"key":key,"text":"","array":graph||to=="recipient_email"||fields["to"]["array"]==true,"encoding":if graph{"graph_recipients"}else{""},"editable":true,"optional":true});
                }
            }
        }
    }
    if fields["to"]["key"] == "recipient_email" {
        for label in ["cc", "bcc"] {
            if fields[label]["key"] == label && fields[label]["array"] == true {
                fields[label]["encoding"] = json!("email_addresses");
            }
        }
    }
    fields
}

// Only these existing body alternatives are rewritten; remote drafts and MIME
// messages cannot be changed by editing local preview fields.
pub const EMAIL_BODY_KEYS: &[&str] = &[
    "body",
    "message_body",
    "body_text",
    "textBody",
    "plaintextBody",
    "content",
    "message",
    "body_html",
    "html_body",
    "htmlBody",
];
pub fn opaque_email(value: &Value) -> bool {
    [
        "raw",
        "mime",
        "mime_message",
        "raw_message",
        "draft_id",
        "draftId",
        "draft",
    ]
    .iter()
    .any(|key| value.get(*key).is_some_and(|v| !v.is_null()))
}
pub fn html_body(value: &Value, key: &str) -> bool {
    matches!(key, "body_html" | "html_body" | "htmlBody")
        || (!matches!(key, "body_text" | "textBody" | "plaintextBody")
            && (value["is_html"] == true || value["body_type"] == "html"))
}
fn escaped_html(text: &str) -> String {
    format!(
        "<p>{}</p>",
        text.replace('&', "&amp;")
            .replace('<', "&lt;")
            .replace('>', "&gt;")
            .replace('\"', "&quot;")
            .replace('\r', "")
            .replace('\n', "<br>")
    )
}
fn synchronize_email_body(next: &mut Value, meta: &Value, text: &str) -> Result<()> {
    let key = meta["key"].as_str().context("Missing body field")?;
    if key.starts_with('/') {
        // Graph exposes one typed body. A second body outside that envelope is
        // ambiguous, so retain it and refuse the edit rather than sending it.
        let envelope = if key.starts_with("/message/") {
            &next["message"]
        } else {
            &*next
        };
        ensure!(
            EMAIL_BODY_KEYS
                .iter()
                .filter(|k| !matches!(**k, "body" | "message"))
                .all(|k| envelope.get(*k).is_none_or(Value::is_null)),
            "This email has an unsupported body alternative; request a new draft"
        );
        if key.starts_with("/message/") {
            ensure!(
                EMAIL_BODY_KEYS
                    .iter()
                    .filter(|k| **k != "message")
                    .all(|k| next.get(*k).is_none_or(Value::is_null)),
                "This email has an unsupported body alternative; request a new draft"
            );
        }
        return Ok(());
    }
    let html = meta["format"] == "html";
    for alias in EMAIL_BODY_KEYS {
        let Some(old) = next.get(*alias) else {
            continue;
        };
        if old.is_null() {
            continue;
        }
        ensure!(
            old.is_string(),
            "This email has an unsupported body alternative; request a new draft"
        );
        let alternative_html = html_body(next, alias);
        ensure!(
            !html || alternative_html,
            "This HTML draft has an unsupported plain alternative; request a new draft"
        );
        next[*alias] = json!(if alternative_html && !html {
            escaped_html(text)
        } else {
            text.to_owned()
        });
    }
    Ok(())
}
// Pre-upgrade pending drafts may already contain edited plain text and stale
// HTML. Refuse them until an explicit Save regenerates the alternatives. Never
// repair a payload silently during approval or dispatch.
pub fn validate_email_delivery(card: &Value) -> Result<()> {
    ensure!(card["draft_contract_changed"] != true, "This draft changed after review. Load the updated preview before sending. Nothing was sent.");
    if card["email_send"] == true && crate::email_draft_preview::reference(&card["input"]).is_some() {
        ensure!(card["remote_draft_preview"] == true, "Load the complete remote draft before approving this send. Nothing was sent.");
    }
    if card["kind"] != "email" || card["edited_by_user"] != true {
        return Ok(());
    }
    ensure!(
        !opaque_email(&card["input"]),
        "This remote draft or MIME message cannot use local edits; request a new draft"
    );
    let current = crate::connector_artifacts::email_fields(&card["input"]);
    let original = crate::connector_artifacts::email_fields(&card["original_input"]);
    let body_changed = current["body"]["text"] != original["body"]["text"]
        || EMAIL_BODY_KEYS
            .iter()
            .any(|key| card["input"].get(*key) != card["original_input"].get(*key));
    if !body_changed {
        return Ok(());
    }
    let text = current["body"]["text"]
        .as_str()
        .context("Edited email body is no longer available")?;
    let mut coherent = card["input"].clone();
    synchronize_email_body(&mut coherent, &current["body"], text)?;
    ensure!(
        coherent == card["input"],
        "This saved draft has an older body alternative. Open Edit draft and Save edits before sending."
    );
    Ok(())
}

pub fn read_only(card: &Value) -> bool {
    card["read_only"] == true
        || card["display_read_only"] == true
        || crate::connector_artifacts::read_only_hint(&json!({"tool_name":card["tool"]}))
        || card["tool"]
            .as_str()
            .unwrap_or("")
            .to_ascii_lowercase()
            .split('_')
            .any(|part| {
                matches!(
                    part,
                    "get" | "list" | "search" | "fetch" | "read" | "query" | "find"
                )
            })
}

pub fn fields(card: &Value) -> Value {
    let mut out = json!({});
    if read_only(card) {
        return out;
    }
    let keys: &[&str] = match card["kind"].as_str().unwrap_or("") {
        "task" => &[
            "title",
            "name",
            "content",
            "summary",
            "description",
            "notes",
            "desc",
            "item_name",
            "due",
            "due_date",
            "due_on",
            "due_at",
        ],
        "calendar" | "meeting" => &[
            "title",
            "summary",
            "subject",
            "topic",
            "description",
            "agenda",
            "location",
            "start",
            "end",
            "start_time",
            "end_time",
        ],
        "message" => &["text", "content", "message", "body"],
        "repository" | "support" => &["title", "subject", "body", "description"],
        _ => &[],
    };
    for key in keys {
        if let Some(text) = card["input"][key].as_str() {
            let multiline = matches!(
                *key,
                "description"
                    | "notes"
                    | "desc"
                    | "agenda"
                    | "text"
                    | "content"
                    | "message"
                    | "body"
            );
            out[key] = json!({"key":key,"text":text,"label":key.replace('_', " "),"type":if multiline {"textarea"} else {"text"},"editable":true});
        }
    }
    out
}

pub fn apply(card: &Value, edits: &Value) -> Result<Value> {
    ensure!(
        !read_only(card),
        "Read-only connector inputs cannot be edited here"
    );
    let current = &card["input"];
    let email = card["kind"] == "email";
    ensure!(
        !email || !opaque_email(current),
        "Remote drafts and MIME messages cannot be edited here; request a new draft"
    );
    let known = if email {
        crate::connector_artifacts::email_fields(current)
    } else {
        fields(card)
    };
    let edits = edits.as_object().context("Draft edits must be an object")?;
    ensure!(
        !edits.is_empty() && edits.len() <= 16,
        "Choose supported draft fields to edit"
    );
    let mut next = current.clone();
    for (field, value) in edits {
        let meta = &known[field];
        ensure!(
            meta["editable"] == true && (!email || field != "from"),
            "This draft field is not editable"
        );
        let value = value.as_str().context("Draft edits must be text")?;
        let multiline = (email && field == "body") || meta["type"] == "textarea";
        ensure!(
            value.len() <= if multiline { 100_000 } else { 8_000 },
            "Draft field is too long"
        );
        ensure!(
            multiline || !value.chars().any(char::is_control),
            "Headers and single-line fields cannot contain control characters"
        );
        let key = meta["key"].as_str().context("Missing draft field")?;
        let old = if key.starts_with('/') {
            current.pointer(key)
        } else {
            current.get(key)
        }
        .or_else(|| (meta["optional"] == true).then_some(&Value::Null))
        .context("Draft field is no longer present")?;
        let recipients = if email && matches!(field.as_str(), "to" | "cc" | "bcc") {
            Some(crate::email_contacts::parse(value)?)
        } else {
            None
        };
        if meta["encoding"] == "primary_and_extra_recipients" {
            let rows = recipients.as_ref().context("Missing recipients")?;
            next["recipient_email"] = rows
                .first()
                .map(|r| r["email"].clone())
                .unwrap_or(json!(""));
            next["extra_recipients"] = json!(
                rows.iter()
                    .skip(1)
                    .map(|r| r["email"].clone())
                    .collect::<Vec<_>>()
            );
            continue;
        }
        let replacement = if meta["encoding"] == "email_addresses" {
            json!(
                recipients
                    .as_ref()
                    .context("Missing recipients")?
                    .iter()
                    .map(|r| r["email"].clone())
                    .collect::<Vec<_>>()
            )
        } else if meta["encoding"] == "graph_recipients" {
            let rows = old.as_array().cloned().unwrap_or_default();
            let mut result = Vec::new();
            for recipient in recipients.as_ref().context("Missing recipients")? {
                let address = recipient["email"].as_str().unwrap();
                let mut row = rows
                    .iter()
                    .find(|r| {
                        r["emailAddress"]["address"]
                            .as_str()
                            .is_some_and(|a| a.eq_ignore_ascii_case(address))
                    })
                    .cloned()
                    .unwrap_or_else(|| json!({"emailAddress":{"address":address}}));
                if recipient["name"] != "" {
                    row["emailAddress"]["name"] = recipient["name"].clone();
                }
                result.push(row);
            }
            json!(result)
        } else if meta["array"] == true {
            if let Some(recipients) = &recipients {
                json!(
                    recipients
                        .iter()
                        .map(|r| r["text"].clone())
                        .collect::<Vec<_>>()
                )
            } else {
                json!(
                    value
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                )
            }
        } else {
            json!(value)
        };
        if key.starts_with('/') {
            if meta["optional"] == true {
                let (parent, field) = key.rsplit_once('/').context("Invalid field path")?;
                next.pointer_mut(parent)
                    .and_then(Value::as_object_mut)
                    .context("Draft envelope changed")?
                    .insert(field.into(), replacement);
            } else {
                *next
                    .pointer_mut(key)
                    .context("Draft field is no longer present")? = replacement;
            }
        } else {
            next[key] = replacement;
        }
    }
    if email {
        if let Some(text) = edits.get("body").and_then(Value::as_str) {
            synchronize_email_body(&mut next, &known["body"], text)?;
        }
    }
    ensure!(
        next.to_string().len() <= 200_000,
        "Connector input too large for review"
    );
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn email_body_alternatives_follow_reviewed_plain_text_and_keep_headers() {
        for alias in ["htmlBody", "html_body", "body_html"] {
            let mut input = json!({"body":"Keep. DELETE.","textBody":"Keep. DELETE.","plaintextBody":"Keep. DELETE.","to":["a@example.invalid"],"cc":["c@example.invalid"],"bcc":["b@example.invalid"],"subject":"Review","replyThreadId":"thread","attachments":[{"id":"file"}]});
            input[alias] = json!("<p><strong>Keep. DELETE.</strong></p>");
            let card = json!({"kind":"email","input":input});
            let headers = apply(&card, &json!({"subject":"New subject"})).unwrap();
            assert_eq!(
                headers[alias], input[alias],
                "Header edits preserve HTML formatting"
            );
            let next = apply(
                &card,
                &json!({"body":"Keep <exact> & safe.\nSignature retained"}),
            )
            .unwrap();
            assert_eq!(
                next[alias],
                "<p>Keep &lt;exact&gt; &amp; safe.<br>Signature retained</p>"
            );
            assert_eq!(next["textBody"], next["body"]);
            assert_eq!(next["plaintextBody"], next["body"]);
            for key in ["to", "cc", "bcc", "subject", "replyThreadId", "attachments"] {
                assert_eq!(next[key], input[key]);
            }
        }
    }
    #[test]
    fn email_body_legacy_alternative_edit_cannot_hide_behind_unchanged_primary() {
        let original = json!({"body":"Original","htmlBody":"<p>Original</p>"});
        let mut edited = original.clone();
        edited["htmlBody"] = json!("<p>Different hidden content</p>");
        let card =
            json!({"kind":"email","edited_by_user":true,"original_input":original,"input":edited});
        assert!(
            validate_email_delivery(&card)
                .unwrap_err()
                .to_string()
                .contains("older body alternative")
        );
        let repaired = apply(&card, &json!({"body":"Original"})).unwrap();
        assert_eq!(repaired["htmlBody"], "<p>Original</p>");
        let mut card = card;
        card["input"] = repaired;
        validate_email_delivery(&card).unwrap();
    }
    #[test]
    fn email_body_html_only_metadata_and_aliases_remain_html() {
        for alias in ["htmlBody", "html_body", "body_html"] {
            let mut input = json!({"to":"a@example.invalid","subject":"Review"});
            input[alias] = json!("<p>Original</p>");
            let fields = crate::connector_artifacts::email_fields(&input);
            assert_eq!(fields["body"]["format"], "html");
            assert_eq!(fields["body"]["key"], alias);
            let next = apply(
                &json!({"kind":"email","input":input}),
                &json!({"body":"<p><strong>Edited</strong></p>"}),
            )
            .unwrap();
            assert_eq!(next[alias], "<p><strong>Edited</strong></p>");
        }
        let input = json!({"body":"<p>Original</p>","htmlBody":"<p>Original</p>","is_html":true});
        assert_eq!(
            crate::connector_artifacts::email_fields(&input)["body"]["format"],
            "html"
        );
        let next = apply(
            &json!({"kind":"email","input":input}),
            &json!({"body":"<p>Edited</p>"}),
        )
        .unwrap();
        assert_eq!(next["body"], next["htmlBody"]);
    }
    #[test]
    fn email_body_opaque_or_ambiguous_alternatives_refuse_without_mutation() {
        for key in ["raw", "draft_id", "draftId", "mime_message"] {
            let mut input = json!({"body":"Old","to":"a@example.invalid"});
            input[key] = json!("opaque");
            assert!(
                apply(
                    &json!({"kind":"email","input":input}),
                    &json!({"body":"New"})
                )
                .is_err()
            );
        }
        for alternative in [json!({"content":"hidden"}), json!(["hidden"])] {
            let input = json!({"body":"Old","htmlBody":alternative});
            assert!(
                apply(
                    &json!({"kind":"email","input":input}),
                    &json!({"body":"New"})
                )
                .is_err()
            );
        }
        for input in [
            json!({"body":{"contentType":"HTML","content":"<p>Old</p>"},"htmlBody":"hidden"}),
            json!({"message":{"body":{"contentType":"Text","content":"Old"}},"body":"hidden"}),
        ] {
            assert!(
                apply(
                    &json!({"kind":"email","input":input}),
                    &json!({"body":"New"})
                )
                .is_err()
            );
        }
        let input = json!({"body":"<p>Old</p>","is_html":true,"textBody":"Old"});
        assert!(
            apply(
                &json!({"kind":"email","input":input}),
                &json!({"body":"<p>New</p>"})
            )
            .is_err()
        );
    }
    #[test]
    fn recipient_chips_preserve_names_and_add_optional_copy_fields() {
        let input = json!({"to":["old@example.com"],"subject":"Keep","body":"Keep","attachments":["keep.pdf"]});
        let next=apply(&json!({"kind":"email","input":input}),&json!({"to":"\"Smith, Jane\" <jane@example.com>, second@example.com","cc":"old@example.com","bcc":"hidden@example.com"})).unwrap();
        assert_eq!(next["to"].as_array().unwrap().len(), 2);
        assert_eq!(next["to"][0], "\"Smith, Jane\" <jane@example.com>");
        assert_eq!(next["cc"], json!(["old@example.com"]));
        assert_eq!(next["bcc"], json!(["hidden@example.com"]));
        assert_eq!(next["attachments"], input["attachments"]);
        let graph = json!({"message":{"toRecipients":[{"emailAddress":{"address":"old@example.com"}}],"subject":"Keep"}});
        let next = apply(
            &json!({"kind":"email","input":graph}),
            &json!({"cc":"Copy <copy@example.com>","bcc":"hidden@example.com"}),
        )
        .unwrap();
        assert_eq!(
            next["message"]["ccRecipients"][0]["emailAddress"]["name"],
            "Copy"
        );
        assert_eq!(
            next["message"]["bccRecipients"][0]["emailAddress"]["address"],
            "hidden@example.com"
        );
    }
    #[test]
    fn split_gmail_recipients_expose_copy_fields_and_round_trip_moves() {
        let input = json!({"recipient_email":"first@example.com","extra_recipients":["second@example.com"],"body":"Keep","subject":"Keep","attachment":{"name":"keep.pdf"},"thread_id":"keep-thread"});
        let fields = crate::connector_artifacts::email_fields(&input);
        assert_eq!(
            fields["to"]["text"],
            "first@example.com, second@example.com"
        );
        assert_eq!(fields["cc"]["optional"], true);
        assert_eq!(fields["bcc"]["array"], true);
        let next = apply(&json!({"kind":"email","input":input}), &json!({"to":"second@example.com, third@example.com","cc":"first@example.com","bcc":"hidden@example.com"})).unwrap();
        assert_eq!(next["recipient_email"], "second@example.com");
        assert_eq!(next["extra_recipients"], json!(["third@example.com"]));
        assert_eq!(next["cc"], json!(["first@example.com"]));
        assert_eq!(next["bcc"], json!(["hidden@example.com"]));
        assert_eq!(next["attachment"], input["attachment"]);
        assert_eq!(next["thread_id"], input["thread_id"]);
        let without_extras = apply(
            &json!({"kind":"email","input":next}),
            &json!({"to":"only@example.com"}),
        )
        .unwrap();
        assert_eq!(without_extras["extra_recipients"], json!([]));
        let nullable = json!({"kind":"email","input":{"recipient_email":"first@example.com","cc":null,"bcc":null}});
        let copied = apply(&nullable, &json!({"cc":"Copy Person <copy@example.com>","bcc":"Hidden Person <hidden@example.com>"})).unwrap();
        assert_eq!(copied["cc"], json!(["copy@example.com"]));
        assert_eq!(copied["bcc"], json!(["hidden@example.com"]));
        let unknown = json!({"kind":"email","input":{"recipient_email":"first@example.com","extra_recipients":[{"address":"unknown@example.com"}]}});
        assert!(apply(&unknown, &json!({"to":"replacement@example.com"})).is_err());
    }
    #[test]
    fn graph_draft_preserves_envelope_attachments_and_matching_recipient_names() {
        let input = json!({"message":{"subject":"Review","toRecipients":[{"emailAddress":{"address":"old@example.invalid","name":"Old name"}}],"ccRecipients":[],"body":{"contentType":"HTML","content":"<p>Original</p>"},"attachments":[{"name":"review.pdf","contentBytes":"fixture-only"}],"from":{"emailAddress":{"address":"owner@example.invalid"}},"internetMessageHeaders":[{"name":"x-example","value":"keep"}]},"saveToSentItems":false});
        let card = json!({"kind":"email","input":input});
        let meta = crate::connector_artifacts::email_fields(&input);
        assert_eq!(meta["body"]["format"], "html");
        assert_eq!(meta["from"]["editable"], false);
        let edited = apply(&card, &json!({"to":"new@example.invalid, old@example.invalid","cc":"copy@example.invalid","subject":"Updated","body":"<p>Edited</p>"})).unwrap();
        assert_eq!(
            edited["message"]["toRecipients"][1],
            input["message"]["toRecipients"][0]
        );
        assert_eq!(
            edited["message"]["toRecipients"][0],
            json!({"emailAddress":{"address":"new@example.invalid"}})
        );
        assert_eq!(
            edited["message"]["attachments"],
            input["message"]["attachments"]
        );
        assert_eq!(
            edited["message"]["internetMessageHeaders"],
            input["message"]["internetMessageHeaders"]
        );
        assert_eq!(edited["message"]["from"], input["message"]["from"]);
        assert_eq!(edited["message"]["body"]["contentType"], "HTML");
        assert_eq!(edited["message"]["body"]["content"], "<p>Edited</p>");
        assert_eq!(edited["saveToSentItems"], false);
        assert_eq!(
            apply(&card, &json!({"to":"Name <a@example.invalid>"})).unwrap()["message"]["toRecipients"]
                [0]["emailAddress"]["name"],
            "Name"
        );
        assert!(apply(&card, &json!({"from":"spoof@example.invalid"})).is_err());
        assert!(
            apply(
                &card,
                &json!({"subject":"Header\r\nBcc:bad@example.invalid"})
            )
            .is_err()
        );
    }
    #[test]
    fn unsupported_email_shapes_and_read_queries_cannot_be_rewritten() {
        for value in [
            json!({"raw":"encoded-mime"}),
            json!({"draft_id":"draft-42"}),
            json!({"toRecipients":[{"emailAddress":{"address":"a@example.invalid"},"extra":"retain"}]}),
            json!({"body":{"contentType":"Other","content":"opaque"}}),
        ] {
            let card = json!({"kind":"email","input":value});
            assert!(apply(&card, &json!({"to":"b@example.invalid"})).is_err());
            assert!(apply(&card, &json!({"body":"replacement"})).is_err());
        }
        for tool in [
            "get_message",
            "GMAIL_GET_MESSAGE",
            "mcp__app__listTasks",
            "search_issues",
        ] {
            assert!(
                apply(
                    &json!({"kind":"task","tool":tool,"input":{"title":"Query"}}),
                    &json!({"title":"Other"})
                )
                .is_err()
            );
        }
        assert!(
            apply(
                &json!({"kind":"task","read_only":true,"input":{"title":"Query"}}),
                &json!({"title":"Other"})
            )
            .is_err()
        );
    }
    #[test]
    fn task_and_calendar_edits_preserve_routing_types_and_time_zones() {
        let input = json!({"title":"Draft","description":"Original","due_date":"2026-09-20","assignee_id":42,"labels":["review"],"completed":false,"start":{"dateTime":"2026-09-20T10:00:00-04:00","timeZone":"America/New_York"}});
        let card = json!({"kind":"task","tool":"create_task","input":input});
        let next = apply(
            &card,
            &json!({"title":"Final","description":"Line one\nLine two","due_date":"2026-09-21"}),
        )
        .unwrap();
        for key in ["assignee_id", "labels", "completed", "start"] {
            assert_eq!(next[key], input[key]);
        }
        for edits in [
            json!({"assignee_id":"43"}),
            json!({"title":42}),
            json!({"start":"tomorrow"}),
            json!({"title":"bad\nheader"}),
            json!({"missing":"value"}),
        ] {
            assert!(apply(&card, &edits).is_err());
        }
        let event = json!({"kind":"calendar","input":{"summary":"Meeting","start":"2026-09-20T10:00:00-04:00","end":"2026-09-20T11:00:00-04:00","calendar_id":"primary"}});
        let next = apply(&event, &json!({"summary":"Planning"})).unwrap();
        assert_eq!(next["start"], event["input"]["start"]);
        assert_eq!(next["end"], event["input"]["end"]);
        assert_eq!(next["calendar_id"], "primary");
        assert!(
            apply(
                &json!({"kind":"record","input":{"title":"Unknown"}}),
                &json!({"title":"Changed"})
            )
            .is_err()
        );
    }
}
