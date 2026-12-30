//! Private website sign-in is a human handoff. No agent tool can call this
//! endpoint, select an entry, acquire a secret reference or inspect the form.
use super::driver::GuestBrowser;
use crate::{
    runtime::Shared,
    user_tasks::UserTask,
    web::{self, Error},
};
use anyhow::{Result, ensure};
use axum::{
    Json,
    extract::{Path, State, rejection::JsonRejection},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::time::Duration;

#[derive(Deserialize)]
pub(crate) struct Request {
    bot_id: String,
    run_id: String,
    #[serde(flatten)]
    action: Action,
}
#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Action {
    // Read-only card hint. Never returns the website or a submission stamp.
    Check {},
    Inspect {},
    Submit {
        origin: String,
        stamp: String,
        username: String,
        password: String,
        vault: Option<Version>,
        correction: Option<uuid::Uuid>,
    },
}
impl Action {
    fn inspection(&self) -> Value {
        // Cards have a short screen lease and can recheck later. Only an
        // explicit inspection should wait for the page to finish loading.
        json!({"op":"login_inspect","wait":matches!(self, Self::Inspect {})})
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Version {
    scope: String,
    revision: i64,
}
const UNSUPPORTED: &str =
    "Kindred couldn’t verify a supported website sign-in form. Take over to sign in yourself.";
const CHANGED: &str = "The sign-in page changed. Close this window and check the website again.";
const UNCERTAIN: &str =
    "Kindred couldn’t confirm submission. Take over to check the page before continuing.";

fn waiting(app: &Shared, id: &str, request: &Request) -> Result<UserTask> {
    let task = app.db.user_task(id)?;
    ensure!(
        task.bot_id == request.bot_id
            && task.run_id == request.run_id
            && task
                .authentication
                .as_ref()
                .is_some_and(|a| a["method"] == "signin")
            && task.status == "pending"
            && app.db.run(&task.run_id)?.status == "awaiting_user"
            && !app.db.cancelled(&task.run_id)
            && !app.db.pushed_followups_pending(&task.run_id)?,
        "This website sign-in request is no longer waiting."
    );
    Ok(task)
}
fn valid_origin(origin: &str) -> bool {
    origin.len() <= 512
        && reqwest::Url::parse(origin).is_ok_and(|url| {
            url.scheme() == "https" && url.origin().ascii_serialization() == origin
        })
}
fn validate(action: &Action) -> Result<()> {
    if let Action::Submit {
        origin,
        stamp,
        username,
        password,
        ..
    } = action
    {
        ensure!(
            valid_origin(origin)
                && stamp.len() == 64
                && stamp.bytes().all(|x| x.is_ascii_hexdigit()),
            "Invalid website sign-in."
        );
        ensure!(
            username.len() <= 512
                && !password.is_empty()
                && password.len() <= 8192
                && !username
                    .chars()
                    .chain(password.chars())
                    .any(char::is_control),
            "Check your username and password."
        );
    }
    Ok(())
}
fn attempted(app: &Shared, task: &UserTask) -> Result<bool> {
    Ok(app.db.0.lock().unwrap().query_row(
        "SELECT EXISTS(SELECT 1 FROM user_task_code_attempt WHERE task_id=?1)",
        [&task.id],
        |row| row.get(0),
    )?)
}

// Only the owner sees this classification. Never trust an arbitrary guest
// error, field label or URL, including alongside otherwise valid metadata.
fn inspection_reason(value: &Value) -> Option<&str> {
    match value.get("reason")?.as_str() {
        Some(
            reason @ ("navigation" | "not_focused" | "loading" | "no_password" | "identifier"
            | "verification" | "embedded" | "multiple" | "filled" | "new_password"
            | "unsupported"),
        ) => Some(reason),
        _ => Some("unsupported"),
    }
}

// The owner's explicit inspection may name the site even when its form needs
// manual control. Passive card checks still learn only the reason.
fn unavailable(value: &Value, reason: &str, preview: bool) -> Value {
    let mut reply = json!({"status":"unavailable","reason":reason});
    if let Some(origin) = value["origin"]
        .as_str()
        .filter(|o| !preview && valid_origin(o))
    {
        reply["origin"] = json!(origin);
    }
    reply
}

// Keep only known typed metadata. Never relay guest messages or extra fields.
fn inspected(value: &Value) -> Result<Value> {
    let origin = value["origin"].as_str().unwrap_or("");
    let stamp = value["stamp"].as_str().unwrap_or("");
    ensure!(
        valid_origin(origin)
            && stamp.len() == 64
            && stamp.bytes().all(|x| x.is_ascii_hexdigit())
            && value["username"].is_boolean(),
        UNSUPPORTED
    );
    let mut receipt = json!({"origin":origin,"stamp":stamp,"username":value["username"]});
    if let Some(step) = value.get("step") {
        ensure!(
            (step == "identifier" || step == "docmost") && value["username"] == true,
            UNSUPPORTED
        );
        receipt["step"] = step.clone();
    }
    if let Some(icon) = value["icon"].as_str().filter(|s| valid_icon(s)) {
        receipt["icon"] = json!(icon);
    }
    Ok(receipt)
}

// Only the dedicated owner inspection can show a re-encoded 32px PNG.
// Never forward a remote URL or any site-provided markup.
fn valid_icon(value: &str) -> bool {
    use base64::{Engine, engine::general_purpose::STANDARD};
    let Some(encoded) = value.strip_prefix("data:image/png;base64,") else {
        return false;
    };
    value.len() <= 12000
        && STANDARD.decode(encoded).is_ok_and(|bytes| {
            bytes.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x20\0\0\0\x20")
        })
}

fn reserve(app: &Shared, task: &UserTask, vault: Option<&Version>) -> Result<()> {
    // Compare the revision in the same statement as the single-use claim.
    let (scope, revision) = vault
        .map(|v| (Some(v.scope.as_str()), v.revision))
        .unwrap_or((None, 0));
    let c = app.db.0.lock().unwrap();
    ensure!(c.execute("INSERT OR IGNORE INTO user_task_code_attempt(task_id)
        SELECT t.id FROM user_tasks t JOIN runs r ON t.run_id=r.id
        WHERE t.id=?1 AND t.bot_id=?2 AND t.run_id=?3 AND r.bot_id=t.bot_id
        AND t.status='pending' AND r.status='awaiting_user'
        AND (?4 IS NULL OR EXISTS(SELECT 1 FROM login_vault WHERE scope=?4 AND revision=?5 AND envelope IS NOT NULL))",
        rusqlite::params![task.id,task.bot_id,task.run_id,scope,revision])?==1,
        "Sign-in was already attempted or the request or saved login changed. Check the computer.");
    Ok(())
}

// A definitive decline is different from losing contact with the guest.
// Keep the original claim spent. Only the owner holding the rejection may
// submit a correction, against the same document, once per decline.
fn decline(app: &Shared, task: &UserTask, stamp: &str) -> Result<Value> {
    let correction = uuid::Uuid::new_v4().to_string();
    let c = app.db.0.lock().unwrap();
    c.execute(
        "INSERT INTO user_task_login_correction(task_id,stamp,correction) VALUES(?1,?2,?3)",
        rusqlite::params![task.id, stamp, correction],
    )?;
    Ok(json!({"status":"declined","correction":correction}))
}

// The website may answer with a fresh copy of its form. Bind the owner's one
// correction to that page, and only while it is the same website.
fn declined(app: &Shared, task: &UserTask, origin: &str, page: &Value) -> Result<Value> {
    let Ok(page) = inspected(page) else {
        return Ok(json!({"status":"declined"}));
    };
    if page["origin"] != origin || page.get("step").is_some() {
        return Ok(json!({"status":"declined"}));
    }
    let mut reply = decline(app, task, page["stamp"].as_str().unwrap_or(""))?;
    reply["stamp"] = page["stamp"].clone();
    reply["username"] = page["username"].clone();
    Ok(reply)
}

fn claim_correction(
    app: &Shared,
    task: &UserTask,
    stamp: &str,
    correction: &uuid::Uuid,
) -> Result<()> {
    let c = app.db.0.lock().unwrap();
    ensure!(
        c.execute(
            "DELETE FROM user_task_login_correction WHERE task_id=?1 AND stamp=?2 AND correction=?3
        AND EXISTS(SELECT 1 FROM user_tasks t JOIN runs r ON t.run_id=r.id
        WHERE t.id=?1 AND t.bot_id=?4 AND t.run_id=?5 AND r.bot_id=t.bot_id
        AND t.status='pending' AND r.status='awaiting_user')",
            rusqlite::params![
                task.id,
                stamp,
                correction.to_string(),
                task.bot_id,
                task.run_id
            ],
        )? == 1,
        UNCERTAIN
    );
    Ok(())
}

pub(crate) async fn handle(
    State(app): State<Shared>,
    Path(id): Path<String>,
    payload: Result<Json<Request>, JsonRejection>,
) -> Result<Json<Value>, Error> {
    let Json(request) = payload
        .map_err(|_| Error::with_status(StatusCode::BAD_REQUEST, "Invalid website sign-in."))?;
    let task = waiting(&app, &id, &request)?;
    validate(&request.action)?;
    let preview = matches!(request.action, Action::Check {});
    let read_only = !matches!(request.action, Action::Submit { .. });
    // Report closed, owner-only states. Even a malformed guest response must
    // never turn into UI text or a partially usable sign-in approval.
    let blocked = |reason: &str| {
        if read_only {
            Ok(Json(json!({"status":"unavailable","reason":reason})))
        } else {
            Err(Error::with_status(StatusCode::PRECONDITION_FAILED, CHANGED))
        }
    };
    let Some(slot) = app.db.existing_screen(&task.bot_id)? else {
        return blocked("no_computer");
    };
    let lock = app.screen_lock(slot);
    let wait = Duration::from_secs(if preview { 1 } else { 10 });
    let Ok(_lease) = tokio::time::timeout(wait, lock.lock()).await else {
        return blocked("busy");
    };
    let check = || -> Result<bool, Error> {
        waiting(&app, &id, &request)?;
        Ok(web::screen_ready(&app, slot).is_ok()
            && !app.db.screen_takeover(slot)?
            && !app.db.bot(&task.bot_id)?.profile.archived)
    };
    if !check()? {
        return blocked("busy");
    }
    // Once an attempt is claimed, even a transport error may mean it was
    // delivered. Don't invite the owner to unlock or submit a second time.
    if attempted(&app, &task)?
        && !matches!(
            request.action,
            Action::Submit {
                correction: Some(_),
                vault: None,
                ..
            }
        )
    {
        if !read_only {
            return Err(Error::with_status(StatusCode::CONFLICT, UNCERTAIN));
        }
        return blocked("attempted");
    }
    // A card hint must not keep the screen lease through a stalled guest
    // connection. Drop the private driver on timeout, before any submission.
    let inspect_page = async {
        let mut browser = GuestBrowser::login(&app, &task.bot_id, slot).await?;
        let reply = browser.request(request.action.inspection()).await?;
        Ok::<_, anyhow::Error>((browser, reply))
    };
    let limit = Duration::from_secs(if preview { 6 } else { 25 });
    let result = tokio::time::timeout(limit, inspect_page).await;
    if !check()? {
        return blocked("busy");
    }
    let Ok(Ok((mut browser, reply))) = result else {
        return blocked("browser_unavailable");
    };
    if let Some(reason) = inspection_reason(&reply) {
        if read_only {
            return Ok(Json(unavailable(&reply, reason, preview)));
        }
        return blocked(reason);
    }
    let observed = inspected(&reply)?;
    if preview {
        return Ok(Json(json!({"status":"available"})));
    }
    let Action::Submit {
        origin,
        stamp,
        username,
        password,
        vault,
        correction,
    } = &request.action
    else {
        return Ok(Json(observed));
    };
    if observed["origin"] != *origin
        || observed["stamp"] != *stamp
        // A password step may already have its username. The guest refuses
        // the login when that page names a different account.
        || (observed["username"] == true && username.is_empty())
    {
        return Err(Error::with_status(StatusCode::PRECONDITION_FAILED, CHANGED));
    }
    if let Some(id) = correction {
        // Only a fresh manual entry can correct a rejected login. There is
        // no equivalent transition for codes, MFA, or ambiguous submissions.
        if vault.is_some() || observed["step"] == "identifier" {
            return Err(Error::with_status(StatusCode::CONFLICT, UNCERTAIN));
        }
        claim_correction(&app, &task, stamp, id)?;
    } else {
        reserve(&app, &task, vault.as_ref())?;
    }
    // One claim covers both steps. Only the identifier reaches the guest
    // until it verifies a password form on the original site and tab.
    let observed_docmost = observed["step"] == "docmost";
    let target = if observed["step"] == "identifier" {
        let next = browser
            .request(json!({"op":"login_identifier","origin":origin,
            "stamp":stamp,"username":username}))
            .await
            .map_err(|_| anyhow::anyhow!(UNCERTAIN))?;
        if next["reason"] == "verification" && next["origin"] == *origin {
            return Ok(Json(json!({"status":"verification"})));
        }
        let next = inspected(&next).map_err(|_| anyhow::anyhow!(UNCERTAIN))?;
        if next["origin"] != *origin || next["step"] == "identifier" || !check()? {
            return Err(Error::with_status(StatusCode::CONFLICT, UNCERTAIN));
        }
        next
    } else {
        observed
    };
    // No CLI arguments, generic guest commands, observer calls or tool results.
    let account = if target["username"] == true {
        username.as_str()
    } else {
        ""
    };
    let reply = browser
        .request(
            json!({"op":"login_submit","origin":origin,"stamp":target["stamp"],
        "login":{"username":account,"password":password,"expected_account":username}}),
        )
        .await
        .map_err(|_| anyhow::anyhow!(UNCERTAIN))?;
    if reply["submitted"] != true {
        // Keep control with the owner and never relay site errors.
        if reply["submitted"] == false {
            match reply["reason"].as_str() {
                Some("verification") => return Ok(Json(json!({"status":"verification"}))),
                Some("declined") if target["step"] == "docmost" => {
                    return Ok(Json(if observed_docmost {
                        decline(&app, &task, stamp)?
                    } else {
                        json!({"status":"declined"})
                    }));
                }
                Some("declined") => {
                    return Ok(Json(declined(&app, &task, origin, &reply["page"])?));
                }
                _ => {}
            }
        }
        return Err(Error::with_status(StatusCode::CONFLICT, UNCERTAIN));
    }
    app.db
        .ready_user_task(&task, slot, "done")
        .map_err(|_| anyhow::anyhow!(UNCERTAIN))?;
    // The sign-in form is gone, but only the dedicated adapter also checks
    // the site’s positive response before calling the login verified.
    Ok(Json(
        json!({"status":"ready","verified":target["step"] == "docmost"}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{app, bot};
    use axum::body::{Body, to_bytes};
    use tower::ServiceExt;

    fn paused(method: &str) -> (Shared, UserTask, Value) {
        let app = app();
        let bot = bot(&app.db, "codex");
        app.db.queue(&bot.id, "Check the project", 0).unwrap();
        let run = app.db.claim_bot(&bot.id).unwrap().unwrap();
        let task = app
            .db
            .request_user_task_with_auth(
                &run,
                "Login",
                "Continue the project",
                Some(json!({"method":method,"service":"Example"})),
            )
            .unwrap();
        let body = json!({"run_id":run.id,"bot_id":bot.id,"action":"submit","origin":"https://login.example.test","stamp":"a".repeat(64),"username":"owner@example.test","password":"fixture-only-112"});
        (app, task, body)
    }

    #[test]
    fn only_explicit_inspection_waits_for_page_load() {
        let (_, _, body) = paused("signin");
        let submit = serde_json::from_value::<Request>(body).unwrap().action;
        for (action, wait) in [
            (Action::Check {}, false),
            (Action::Inspect {}, true),
            (submit, false),
        ] {
            assert_eq!(
                action.inspection(),
                json!({"op":"login_inspect","wait":wait})
            );
        }
    }

    #[test]
    fn inspect_and_delivery_are_typed_and_minimal() {
        let (app, task, body) = paused("signin");
        let request = serde_json::from_value::<Request>(body.clone()).unwrap();
        assert!(waiting(&app, &task.id, &request).is_ok());
        assert!(validate(&request.action).is_ok());
        let check = json!({"bot_id":task.bot_id,"run_id":task.run_id,"action":"inspect"});
        assert!(serde_json::from_value::<Request>(check).is_ok());
        for bad in [
            "http://example.test",
            "https://x@example.test",
            "https://example.test/",
            "https://example.test/?query",
            "https://é.test",
            "data:text/plain,hi",
        ] {
            assert!(!valid_origin(bad));
        }
        let observed = json!({"origin":body["origin"],"stamp":body["stamp"],"username":true});
        assert_eq!(inspection_reason(&observed), None);
        for step in ["identifier", "docmost", "untrusted"] {
            let mut result = observed.clone();
            result["step"] = json!(step);
            assert_eq!(inspected(&result).is_ok(), step != "untrusted");
            result["username"] = json!(false);
            assert!(inspected(&result).is_err());
        }
        for (guest, safe) in [
            ("identifier", "identifier"),
            ("filled", "filled"),
            ("navigation", "navigation"),
            ("a private page title", "unsupported"),
        ] {
            assert_eq!(
                inspection_reason(&json!({"reason": guest, "origin": body["password"]})),
                Some(safe)
            );
        }
        let blocked = json!({"reason":"identifier","origin":body["origin"],"title":"private"});
        assert_eq!(
            unavailable(&blocked, "identifier", false),
            json!({"status":"unavailable","reason":"identifier","origin":body["origin"]})
        );
        assert_eq!(
            unavailable(&blocked, "identifier", true),
            json!({"status":"unavailable","reason":"identifier"})
        );
        for guest in [
            json!("https://example.test/private?path"),
            json!("a page title"),
            json!(7),
        ] {
            assert!(
                unavailable(&json!({"origin":guest}), "unsupported", false)
                    .get("origin")
                    .is_none()
            );
        }
        assert_eq!(
            inspection_reason(&json!({"reason":null})),
            Some("unsupported")
        );
        assert!(!valid_icon("https://example.test/favicon.ico"));
        assert!(!valid_icon("data:image/svg+xml;base64,AAAA"));
        assert!(!valid_icon("data:image/png;base64,AAAA"));
        let mut extra = observed.clone();
        extra["icon"] = json!("https://example.test/favicon.ico");
        extra["other"] = body["password"].clone();
        assert_eq!(inspected(&extra).unwrap(), observed);
        assert!(inspected(&body).is_err());
        let mut invalid = body.clone();
        invalid["password"] = json!("line\nbreak");
        assert!(validate(&serde_json::from_value::<Request>(invalid).unwrap().action).is_err());
        app.db.cancel(&task.run_id).unwrap();
        assert!(waiting(&app, &task.id, &request).is_err());
    }

    #[test]
    fn claim_rejects_changed_vault_and_duplicate_delivery() {
        let (app, task, _) = paused("signin");
        let current = Version {
            scope: crate::db::id(),
            revision: 4,
        };
        app.db
            .0
            .lock()
            .unwrap()
            .execute(
                "UPDATE login_vault SET scope=?, revision=4, envelope='{}'",
                [&current.scope],
            )
            .unwrap();
        assert!(
            reserve(
                &app,
                &task,
                Some(&Version {
                    scope: current.scope.clone(),
                    revision: 3
                })
            )
            .is_err()
        );
        assert!(
            reserve(
                &app,
                &task,
                Some(&Version {
                    scope: crate::db::id(),
                    revision: 4
                })
            )
            .is_err()
        );
        assert!(!attempted(&app, &task).unwrap());
        reserve(&app, &task, Some(&current)).unwrap();
        assert!(attempted(&app, &task).unwrap());
        assert!(reserve(&app, &task, None).is_err());
        assert!(reserve(&app, &task, Some(&current)).is_err());
    }

    #[test]
    fn a_decline_allows_an_explicit_correction_only_on_the_original_page() {
        let (app, task, body) = paused("signin");
        let stamp = body["stamp"].as_str().unwrap();
        reserve(&app, &task, None).unwrap();
        let random = uuid::Uuid::new_v4();
        assert!(claim_correction(&app, &task, stamp, &random).is_err());
        let result = decline(&app, &task, stamp).unwrap();
        let id = uuid::Uuid::parse_str(result["correction"].as_str().unwrap()).unwrap();
        assert_eq!(result["status"], "declined");
        assert!(attempted(&app, &task).unwrap());
        assert!(reserve(&app, &task, None).is_err());
        assert!(claim_correction(&app, &task, &"b".repeat(64), &id).is_err());
        assert!(claim_correction(&app, &task, stamp, &random).is_err());
        claim_correction(&app, &task, stamp, &id).unwrap();
        assert!(claim_correction(&app, &task, stamp, &id).is_err());
        let page = json!({"origin":body["origin"],"stamp":"c".repeat(64),"username":false,"title":"private"});
        let origin = body["origin"].as_str().unwrap();
        for bad in [
            Value::Null,
            json!({"origin":"https://other.example.test","stamp":"c".repeat(64),"username":true}),
            json!({"origin":origin,"stamp":"c".repeat(64),"username":true,"step":"identifier"}),
        ] {
            assert_eq!(
                declined(&app, &task, origin, &bad).unwrap(),
                json!({"status":"declined"})
            );
        }
        let fresh = declined(&app, &task, origin, &page).unwrap();
        assert_eq!(fresh["stamp"], page["stamp"]);
        assert_eq!(fresh["username"], false);
        assert!(fresh.get("title").is_none());
        let id = uuid::Uuid::parse_str(fresh["correction"].as_str().unwrap()).unwrap();
        assert!(claim_correction(&app, &task, stamp, &id).is_err());
        claim_correction(&app, &task, &"c".repeat(64), &id).unwrap();
        let next = decline(&app, &task, stamp).unwrap();
        assert_ne!(next["correction"], result["correction"]);
        assert!(claim_correction(&app, &task, stamp, &id).is_err());
        app.db.cancel(&task.run_id).unwrap();
        let fresh = uuid::Uuid::parse_str(next["correction"].as_str().unwrap()).unwrap();
        assert!(claim_correction(&app, &task, stamp, &fresh).is_err());
    }

    #[tokio::test]
    async fn card_and_dialog_do_not_claim_attempts_or_reopen_used_logins() {
        let (app, task, _) = paused("signin");
        let slot = app.db.screen(&task.bot_id).unwrap();
        crate::screen_control::set(&app.db, slot, true, "manual").unwrap();
        let router = web::router(app.clone());
        for (action, reason) in [
            ("check", "busy"),
            ("inspect", "busy"),
            ("check", "attempted"),
            ("inspect", "attempted"),
        ] {
            if action == "check" && reason == "attempted" {
                assert!(!attempted(&app, &task).unwrap());
                crate::screen_control::set(&app.db, slot, false, "manual").unwrap();
                reserve(&app, &task, None).unwrap();
            }
            let payload = json!({"bot_id": task.bot_id, "run_id":task.run_id, "action":action});
            let request = axum::http::Request::post(format!("/api/user-tasks/{}/login", task.id))
                .header("content-type", "application/json")
                .header("authorization", format!("Bearer {}", app.token))
                .body(Body::from(payload.to_string()))
                .unwrap();
            let response = router.clone().oneshot(request).await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&bytes).unwrap(),
                json!({"status":"unavailable","reason":reason})
            );
        }
        assert_eq!(app.db.user_task(&task.id).unwrap().status, "pending");
    }

    #[tokio::test]
    async fn owner_route_rejects_other_tasks_and_never_echoes_credentials() {
        for method in ["signin", "sms"] {
            let (app, task, body) = paused(method);
            let router = web::router(app.clone());
            for field in ["bot_id", "run_id", "action", "origin", "stamp", "extra"] {
                let mut invalid = body.clone();
                invalid[field] = body["password"].clone();
                let request =
                    axum::http::Request::post(format!("/api/user-tasks/{}/login", task.id))
                        .header("content-type", "application/json")
                        .header("authorization", format!("Bearer {}", app.token))
                        .body(Body::from(invalid.to_string()))
                        .unwrap();
                let response = router.clone().oneshot(request).await.unwrap();
                assert!(response.status().is_client_error());
                let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
                assert!(!String::from_utf8_lossy(&bytes).contains("fixture-only"));
            }
            if method != "signin" {
                assert!(waiting(&app, &task.id, &serde_json::from_value(body).unwrap()).is_err());
            }
            assert!(
                !serde_json::to_string(&app.db.events(&task.run_id).unwrap())
                    .unwrap()
                    .contains("fixture-only")
            );
        }
    }
}
