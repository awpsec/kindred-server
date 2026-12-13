//! One encrypted login vault per authenticated profile. Only the client has
//! the unlock key. Keep this table out of workspace exports, settings and
//! model-facing tools. An erased vault retains its scope and revision so that
//! a delayed save from another device cannot recreate it.
use crate::{db, runtime::Shared, web::Error};
use axum::{
    Json,
    extract::{State, rejection::JsonRejection},
    http::StatusCode,
};
use base64::{Engine, engine::general_purpose::STANDARD};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

const MAX_CIPHERTEXT: usize = 512 * 1024;
pub(crate) const REQUEST_MAX_BYTES: usize = MAX_CIPHERTEXT.div_ceil(3) * 4 + 1024;

pub(crate) fn migrate(c: &Connection) -> rusqlite::Result<()> {
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS login_vault(
            singleton INTEGER PRIMARY KEY CHECK(singleton=1),
            scope TEXT NOT NULL,
            revision INTEGER NOT NULL DEFAULT 0,
            envelope TEXT
        );",
    )?;
    c.execute(
        "INSERT OR IGNORE INTO login_vault(singleton,scope) VALUES(1,?)",
        [db::id()],
    )?;
    Ok(())
}

// Require JSON objects (no positional arrays), rejecting duplicate fields
// during deserialization and any extra metadata during validation.
#[derive(Serialize, Deserialize)]
struct Envelope {
    v: u8,
    salt: String,
    iv: String,
    ciphertext: String,
    #[serde(flatten, skip_serializing)]
    extra: Map<String, Value>,
}

impl Envelope {
    fn valid(&self) -> bool {
        self.extra.is_empty()
            && self.v == 1
            && STANDARD.decode(&self.salt).is_ok_and(|s| s.len() == 16)
            && STANDARD.decode(&self.iv).is_ok_and(|s| s.len() == 12)
            && STANDARD
                .decode(&self.ciphertext)
                .is_ok_and(|s| (16..=MAX_CIPHERTEXT).contains(&s.len()))
    }
}

#[derive(Deserialize)]
pub(crate) struct Update {
    scope: String,
    revision: i64,
    // 'null' erases the vault. A missing field must never do that.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    envelope: Option<Envelope>,
    #[serde(flatten)]
    extra: Map<String, Value>,
}

fn unavailable() -> Error {
    Error::with_status(
        StatusCode::INTERNAL_SERVER_ERROR,
        "Saved logins are unavailable.",
    )
}

fn invalid() -> Error {
    Error::with_status(StatusCode::BAD_REQUEST, "Invalid encrypted login vault.")
}

pub(crate) async fn read(State(app): State<Shared>) -> Result<Json<Value>, Error> {
    let (scope, revision, encoded): (String, i64, Option<String>) = app
        .db
        .0
        .lock()
        .map_err(|_| unavailable())?
        .query_row(
            "SELECT scope,revision,envelope FROM login_vault WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .map_err(|_| unavailable())?;
    let envelope = encoded
        .as_deref()
        .map(serde_json::from_str::<Envelope>)
        .transpose()
        .map_err(|_| unavailable())?;
    if envelope.as_ref().is_some_and(|e| !e.valid()) {
        return Err(unavailable());
    }
    Ok(Json(
        json!({"scope":scope,"revision":revision,"envelope":envelope}),
    ))
}

pub(crate) async fn write(
    State(app): State<Shared>,
    request: Result<Json<Update>, JsonRejection>,
) -> Result<Json<Value>, Error> {
    // Never reflect parser diagnostics, invalid field names or storage errors.
    let Json(update) =
        request.map_err(|e| Error::with_status(e.status(), "Invalid encrypted login vault."))?;
    if !update.extra.is_empty()
        || !(0..9_007_199_254_740_991).contains(&update.revision)
        || !uuid::Uuid::parse_str(&update.scope).is_ok_and(|id| id.to_string() == update.scope)
        || update.envelope.as_ref().is_some_and(|e| !e.valid())
    {
        return Err(invalid());
    }
    let encoded = update
        .envelope
        .as_ref()
        .map(serde_json::to_string)
        .transpose()
        .map_err(|_| unavailable())?;
    let c = app.db.0.lock().map_err(|_| unavailable())?;
    if crate::workspace_transfer::frozen(&c).map_err(|_| unavailable())? {
        return Err(Error::with_status(
            StatusCode::CONFLICT,
            "Workspace transfer in progress.",
        ));
    }
    let changed = c
        .execute(
            "UPDATE login_vault SET envelope=?,revision=revision+1
         WHERE singleton=1 AND scope=? AND revision=?",
            params![encoded, update.scope, update.revision],
        )
        .map_err(|_| unavailable())?;
    if changed != 1 {
        return Err(Error::with_status(
            StatusCode::CONFLICT,
            "Saved logins changed. Reopen the vault and try again.",
        ));
    }
    Ok(Json(
        json!({"scope":update.scope,"revision":update.revision + 1}),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{config::Config, runtime::App, web};
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt;

    const TOKEN: &str = "vault-test-owner";

    fn open(path: &str) -> Shared {
        App::open(
            Config {
                database: path.into(),
                ..Config::default()
            },
            TOKEN.into(),
        )
        .unwrap()
    }

    fn envelope(size: usize) -> Value {
        json!({"v":1,"salt":STANDARD.encode([2;16]),"iv":STANDARD.encode([3;12]),
               "ciphertext":STANDARD.encode(vec![4;size])})
    }

    async fn request(router: &Router, token: &str, post: Option<String>) -> (StatusCode, Value) {
        let req = Request::builder()
            .uri("/api/login-vault")
            .method(if post.is_some() { "POST" } else { "GET" })
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(post.unwrap_or_default()))
            .unwrap();
        let response = router.clone().oneshot(req).await.unwrap();
        assert_eq!(response.headers()["cache-control"], "no-store");
        let status = response.status();
        let bytes = to_bytes(response.into_body(), REQUEST_MAX_BYTES)
            .await
            .unwrap();
        (status, serde_json::from_slice(&bytes).unwrap())
    }

    async fn snapshot(router: &Router) -> Value {
        let (status, body) = request(router, TOKEN, None).await;
        assert_eq!(status, StatusCode::OK);
        body
    }

    #[tokio::test]
    async fn scoped_persistent_ciphertext_excluded_from_portable_exports() {
        let root = std::env::temp_dir().join(format!("kindred-vault-{}", db::id()));
        let path = root.join("workspace.db").to_string_lossy().into_owned();
        let router = web::router(open(&path));
        let other = web::router(open(":memory:"));
        let mut update = snapshot(&router).await;
        let scope = update["scope"].clone();
        assert_eq!(update, json!({"scope":scope,"revision":0,"envelope":null}));
        let original = snapshot(&other).await;
        assert_ne!(original["scope"], scope);
        update["envelope"] = envelope(MAX_CIPHERTEXT);
        for post in [None, Some(update.to_string())] {
            assert_eq!(
                request(&router, "wrong", post).await.0,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            request(&other, TOKEN, Some(update.to_string())).await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(snapshot(&other).await, original);
        assert_eq!(
            request(&router, TOKEN, Some(update.to_string())).await,
            (StatusCode::OK, json!({"scope":scope,"revision":1}))
        );
        drop(router);

        let reopened = open(&path);
        let router = web::router(reopened.clone());
        update["revision"] = json!(1);
        assert_eq!(snapshot(&router).await, update);
        let package = reopened.db.prepare_transfer(&db::id(), "test").unwrap();
        assert!(package["tables"].get("login_vault").is_none());
        assert!(!package.to_string().contains(scope.as_str().unwrap()));
        update["envelope"] = Value::Null;
        assert_eq!(
            request(&router, TOKEN, Some(update.to_string())).await.0,
            StatusCode::CONFLICT
        );
        drop(router);
        drop(reopened);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn one_concurrent_writer_wins_and_erase_blocks_stale_recreation() {
        let router = web::router(open(":memory:"));
        let initial = snapshot(&router).await;
        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
        let save = |size| {
            let (gate, router, mut body) = (gate.clone(), router.clone(), initial.clone());
            tokio::spawn(async move {
                body["envelope"] = envelope(size);
                gate.wait().await;
                request(&router, TOKEN, Some(body.to_string())).await.0
            })
        };
        let (a, b) = tokio::join!(save(16), save(32));
        let statuses = [a.unwrap(), b.unwrap()];
        assert!(statuses.contains(&StatusCode::OK));
        assert!(statuses.contains(&StatusCode::CONFLICT));
        let saved = snapshot(&router).await;
        assert_eq!(saved["revision"], 1);
        assert_eq!(
            saved["envelope"],
            envelope(if statuses[0].is_success() { 16 } else { 32 })
        );
        let mut erase = saved.clone();
        erase["envelope"] = Value::Null;
        assert_eq!(
            request(&router, TOKEN, Some(erase.to_string())).await.0,
            StatusCode::OK
        );
        assert_eq!(
            request(&router, TOKEN, Some(saved.to_string())).await.0,
            StatusCode::CONFLICT
        );
        assert_eq!(
            snapshot(&router).await,
            json!({"scope":initial["scope"],"revision":2,"envelope":null})
        );
    }

    #[tokio::test]
    async fn malformed_or_extra_fields_are_never_stored_or_reflected() {
        let router = web::router(open(":memory:"));
        let initial = snapshot(&router).await;
        let scope = &initial["scope"];
        let mut cases = vec![
            json!({"scope":scope,"revision":0}),
            json!({"scope":scope,"revision":0,"envelope":null,"private-input":true}),
            json!({"scope":scope,"revision":"private-input","envelope":null}),
            json!({"scope":scope,"revision":-1,"envelope":null}),
            json!([scope, 0, null]),
        ];
        for (key, value) in [
            ("v", json!(2)),
            ("password", json!("private-input")),
            ("salt", json!(STANDARD.encode([7; 15]))),
            (
                "salt",
                json!(STANDARD.encode([7; 16]).trim_end_matches('=')),
            ),
            ("iv", json!(STANDARD.encode([7; 13]))),
            ("ciphertext", json!("private-input")),
            ("ciphertext", envelope(15)["ciphertext"].take()),
            (
                "ciphertext",
                envelope(MAX_CIPHERTEXT + 1)["ciphertext"].take(),
            ),
        ] {
            let mut malformed = envelope(16);
            malformed[key] = value;
            cases.push(json!({"scope":scope,"revision":0,"envelope":malformed}));
        }
        for body in cases.into_iter().map(|v| v.to_string()).chain([
            format!(r#"{{"scope":{scope},"revision":0,"envelope":null,"envelope":null}}"#),
            "{private-input".into(),
            " ".repeat(REQUEST_MAX_BYTES + 1),
        ]) {
            let (status, response) = request(&router, TOKEN, Some(body)).await;
            assert!(status.is_client_error());
            assert_eq!(response, json!({"error":"Invalid encrypted login vault."}));
        }
        assert_eq!(snapshot(&router).await, initial);
    }
}
