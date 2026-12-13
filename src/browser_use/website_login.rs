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
    Inspect {},
    Submit {
        origin: String,
        stamp: String,
        username: String,
        password: String,
        vault: Option<Version>,
    },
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
    Ok(json!({"origin":origin,"stamp":stamp,"username":value["username"]}))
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

pub(crate) async fn handle(
    State(app): State<Shared>,
    Path(id): Path<String>,
    payload: Result<Json<Request>, JsonRejection>,
) -> Result<Json<Value>, Error> {
    let Json(request) = payload
        .map_err(|_| Error::with_status(StatusCode::BAD_REQUEST, "Invalid website sign-in."))?;
    let task = waiting(&app, &id, &request)?;
    validate(&request.action)?;
    let slot = app
        .db
        .existing_screen(&task.bot_id)?
        .ok_or_else(|| anyhow::anyhow!(UNSUPPORTED))?;
    let lock = app.screen_lock(slot);
    let _lease = tokio::time::timeout(Duration::from_secs(10), lock.lock())
        .await
        .map_err(|_| anyhow::anyhow!("The computer is busy. Try again shortly."))?;
    let check = || -> Result<(), Error> {
        web::screen_ready(&app, slot)?;
        waiting(&app, &id, &request)?;
        if app.db.screen_takeover(slot)? || app.db.bot(&task.bot_id)?.profile.archived {
            return Err(Error::with_status(
                StatusCode::CONFLICT,
                "The computer isn’t available for private sign-in.",
            ));
        }
        Ok(())
    };
    check()?;
    let mut browser = GuestBrowser::login(&app, &task.bot_id, slot)
        .await
        .map_err(|_| anyhow::anyhow!(UNSUPPORTED))?;
    let observed = inspected(
        &browser
            .request(json!({"op":"login_inspect"}))
            .await
            .map_err(|_| anyhow::anyhow!(UNSUPPORTED))?,
    )?;
    check()?;
    let Action::Submit {
        origin,
        stamp,
        username,
        password,
        vault,
    } = &request.action
    else {
        return Ok(Json(observed));
    };
    if observed["origin"] != *origin
        || observed["stamp"] != *stamp
        || observed["username"] != !username.is_empty()
    {
        return Err(Error::with_status(StatusCode::CONFLICT, CHANGED));
    }
    reserve(&app, &task, vault.as_ref())?;
    // Only here does the approved login traverse the private guest channel.
    // No CLI arguments, generic guest commands, observer calls or tool results.
    let reply = browser
        .request(json!({"op":"login_submit","origin":origin,"stamp":stamp,
        "login":{"username":username,"password":password}}))
        .await
        .map_err(|_| anyhow::anyhow!(UNCERTAIN))?;
    if reply["submitted"] != true {
        return Err(Error::with_status(StatusCode::CONFLICT, UNCERTAIN));
    }
    app.db
        .ready_user_task(&task, slot, "done")
        .map_err(|_| anyhow::anyhow!(UNCERTAIN))?;
    Ok(Json(json!({"status":"ready"})))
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
        let mut extra = observed.clone();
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
        reserve(&app, &task, Some(&current)).unwrap();
        assert!(reserve(&app, &task, None).is_err());
        assert!(reserve(&app, &task, Some(&current)).is_err());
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
