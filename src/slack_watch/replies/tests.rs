use super::*;
use crate::slack_watch::tests::{event, setup};
use axum::{Router, routing::post};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

type Posts = Arc<Mutex<Vec<HashMap<String, String>>>>;

struct Fixture {
    app: Shared,
    bot: Bot,
    run: Run,
    watch: Watch,
    account: Account,
    root: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn fixture(write: bool, mode: &str) -> Fixture {
    let (mut app, mut account, watch) = setup();
    let root = std::env::temp_dir().join(format!("kindred-monitor-reply-{}", db::id()));
    std::fs::create_dir_all(&root).unwrap();
    Arc::get_mut(&mut app).unwrap().config.database =
        root.join("kindred.db").to_string_lossy().into();
    let mut bot = app.db.bot(&watch.bot_id).unwrap();
    bot.approval_mode = mode.into();
    app.db.save_bot(&bot).unwrap();
    std::fs::write(
        credential_path(&app),
        json!({format!("slack:{}",account.id):
        json!({"app_token":"xapp-fixture","access_token":"xoxp-fixture"}).to_string()})
        .to_string(),
    )
    .unwrap();
    if write {
        account.scopes.push("chat:write".into());
        app.db
            .0
            .lock()
            .unwrap()
            .execute(
                "UPDATE slack_accounts SET body=?",
                [serde_json::to_string(&account).unwrap()],
            )
            .unwrap();
    }
    let first = event(&account, "700.1", "C123", "channel", "question");
    let mut second = event(&account, "700.2", "D123", "im", "follow up");
    second["event"]["thread_ts"] = json!("699.1");
    for data in [first, second] {
        assert_eq!(ingest(&app.db, &account, &data).unwrap(), 1);
    }
    {
        let c = app.db.0.lock().unwrap();
        c.execute("UPDATE slack_receipts SET received=received-3", [])
            .unwrap();
        c.execute(
            "INSERT OR IGNORE INTO chats(id,name,members) VALUES(?, 'Archived',json_array(?))",
            params![format!("dm-{}", bot.id), bot.id],
        )
        .unwrap();
        c.execute("UPDATE chats SET archived=1", []).unwrap();
    }
    queue_pending(&app.db).unwrap();
    let run = app.db.claim_bot(&bot.id).unwrap().unwrap();
    assert!(
        app.db
            .0
            .lock()
            .unwrap()
            .query_row(
                "SELECT archived FROM chats WHERE id=?",
                [&run.chat_id],
                |r| r.get::<_, bool>(0)
            )
            .unwrap()
    );
    Fixture {
        app,
        bot,
        run,
        watch,
        account,
        root,
    }
}

fn message() -> Value {
    json!({"channel_id":"C123","message_ts":"700.1","text":"Hello <@U456> & welcome!"})
}

async fn mock_slack(
    scopes: &'static str,
    user: &'static str,
    confirm: bool,
) -> (String, Posts, tokio::task::JoinHandle<()>) {
    let posts: Posts = Default::default();
    let log = posts.clone();
    let router = Router::new()
        .route(
            "/auth.test",
            post(move || async move {
                (
                    [("x-oauth-scopes", scopes)],
                    Json(json!({"ok":true,"team_id":"T123","user_id":user})),
                )
            }),
        )
        .route(
            "/chat.postMessage",
            post(move |headers: axum::http::HeaderMap, body: String| {
                let log = log.clone();
                async move {
                    assert_eq!(headers["authorization"], "Bearer xoxp-fixture");
                    let fields: HashMap<String, String> =
                        reqwest::Url::parse(&format!("https://example.org/?{body}"))
                            .unwrap()
                            .query_pairs()
                            .into_owned()
                            .collect();
                    let channel = fields["channel"].clone();
                    log.lock().unwrap().push(fields);
                    // Acknowledgement with no confirmed Slack message timestamp is ambiguous.
                    Json(if confirm {
                        json!({"ok":true,"channel":channel,"ts":"701.1"})
                    } else {
                        json!({"ok":true})
                    })
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (base, posts, task)
}

#[tokio::test]
async fn read_only_wakes_cannot_gain_write_access_retroactively() {
    let f = fixture(false, "full");
    assert!(f.run.prompt.contains("Slack replies are on hold"));
    assert!(
        !crate::runtime::tool_specs_for_run(&f.app, &f.bot, &f.run)
            .iter()
            .any(|t| t["name"] == "slack_reply")
    );
    let c = f.app.db.0.lock().unwrap();
    c.execute(
        "UPDATE slack_accounts SET body=json_set(body,'$.scopes',json_array('chat:write'))",
        [],
    )
    .unwrap();
    assert!(!can_reply(&c, &f.run.id).unwrap());
    assert!(!replied(&c, &f.run.id).unwrap());
}

#[tokio::test]
async fn scoped_replies_preserve_top_level_thread_and_exact_text_once() {
    let f = fixture(true, "full");
    let (base, posts, server) = mock_slack("chat:write, channels:history", "U123", true).await;
    assert!(
        crate::runtime::tool_specs_for_run(&f.app, &f.bot, &f.run)
            .iter()
            .any(|t| t["name"] == "slack_reply")
    );
    for invalid in [
        json!({"channel_id":"C999","message_ts":"700.1","text":"wrong"}),
        json!({"channel_id":"D123","message_ts":"700.1","text":"wrong"}),
        json!({"channel_id":"C123","message_ts":"700.1","thread_ts":"700.2","text":"wrong"}),
    ] {
        assert!(
            reply_at(&f.app, &f.bot, &f.run, &invalid, &base)
                .await
                .is_err()
        );
    }
    let first = message();
    let (left, right) = tokio::join!(
        reply_at(&f.app, &f.bot, &f.run, &first, &base),
        reply_at(&f.app, &f.bot, &f.run, &first, &base)
    );
    assert_eq!(
        [left, right]
            .iter()
            .filter(|r| r.as_ref().is_ok_and(|x| x["ts"] == "701.1"))
            .count(),
        1
    );
    assert!(replied(&f.app.db.0.lock().unwrap(), &f.run.id).unwrap());
    let second = json!({"channel_id":"D123","message_ts":"700.2","text":"Follow-up"});
    assert_eq!(
        reply_at(&f.app, &f.bot, &f.run, &second, &base)
            .await
            .unwrap()["ts"],
        "701.1"
    );
    assert!(!can_reply(&f.app.db.0.lock().unwrap(), &f.run.id).unwrap());
    let posts = posts.lock().unwrap();
    assert_eq!(posts.len(), 2);
    assert_eq!(posts[0].len(), 4);
    assert_eq!(posts[0]["unfurl_links"], "false");
    assert_eq!(posts[0]["unfurl_media"], "false");
    assert!(!posts[0].contains_key("thread_ts"));
    assert_eq!(posts[0]["channel"], "C123");
    assert_eq!(posts[0]["text"], first["text"].as_str().unwrap());
    assert_eq!(posts[1]["thread_ts"], "699.1");
    assert_eq!(posts[1]["channel"], "D123");
    server.abort();
}

#[tokio::test]
async fn uncertain_delivery_survives_retries_and_recovery_without_success_receipt() {
    let f = fixture(true, "full");
    let (base, posts, server) = mock_slack("chat:write", "U123", false).await;
    let result = reply_at(&f.app, &f.bot, &f.run, &message(), &base)
        .await
        .unwrap();
    assert_eq!(result["failed"], true);
    assert!(result["text"].as_str().unwrap().contains("Do not retry"));
    let mut changed = message();
    changed["text"] = json!("changed");
    assert!(
        reply_at(&f.app, &f.bot, &f.run, &changed, &base)
            .await
            .is_err()
    );
    let c = f.app.db.0.lock().unwrap();
    let next = db::id();
    c.execute(
        "INSERT INTO runs(id,bot_id,prompt,status,created,chat_id,round_id)
        SELECT ?,bot_id,prompt,'running',created,chat_id,round_id FROM runs WHERE id=?",
        params![next, f.run.id],
    )
    .unwrap();
    routine_completion::inherit(&c, &f.run.id, &next, &f.run.id).unwrap();
    assert!(!replied(&c, &next).unwrap());
    let remaining = targets(&c, &next).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].channel, "D123");
    assert_eq!(posts.lock().unwrap().len(), 1);
    server.abort();
}

#[tokio::test]
async fn fresh_auth_must_match_account_and_include_write_scope() {
    for (scopes, user) in [("channels:history", "U123"), ("chat:write", "U999")] {
        let f = fixture(true, "full");
        let (base, posts, server) = mock_slack(scopes, user, true).await;
        assert_eq!(
            reply_at(&f.app, &f.bot, &f.run, &message(), &base)
                .await
                .unwrap()["failed"],
            true
        );
        assert!(posts.lock().unwrap().is_empty());
        assert!(!replied(&f.app.db.0.lock().unwrap(), &f.run.id).unwrap());
        server.abort();
    }
}

#[tokio::test]
async fn one_time_review_edits_only_text_and_rechecks_after_approval() {
    for action in ["send", "deny", "pause", "replace"] {
        let f = fixture(true, "ask");
        let (base, posts, server) = mock_slack("chat:write", "U123", true).await;
        let args = message();
        let review = async {
            let id = loop {
                let approvals = f.app.db.approvals().unwrap();
                if let Some(p) = approvals.first() {
                    break p["args"]["artifact_id"].as_str().unwrap().to_owned();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            let card = cards::record(&f.app.db.0.lock().unwrap(), &id).unwrap();
            assert_eq!(card["kind"], "message");
            assert_eq!(card["review_scope"]["origin"], "slack-monitor");
            assert!(cards::update(&f.app,&id,&json!({"action":"edit","revision":card["revision"],"fields":{"channel_id":"C999"}})).is_err());
            let changed=cards::update(&f.app,&id,&json!({"action":"edit","revision":card["revision"],"fields":{"text":"Reviewed reply"}})).unwrap();
            if action == "pause" {
                control(&f.app, None, &f.watch.id, "pause").await.unwrap();
                control(&f.app, None, &f.watch.id, "resume").await.unwrap();
            } else if action == "replace" {
                f.app
                    .db
                    .0
                    .lock()
                    .unwrap()
                    .execute(
                        "UPDATE slack_accounts SET body=json_set(body,'$.revision',?) WHERE id=?",
                        params![db::id(), f.account.id],
                    )
                    .unwrap();
            }
            let decision = if action == "deny" { "deny" } else { "approve" };
            cards::update(
                &f.app,
                &id,
                &json!({"action":decision,"revision":changed["revision"]}),
            )
            .unwrap();
        };
        let (result, _) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(reply_at(&f.app, &f.bot, &f.run, &args, &base), review)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap()["failed"] == true, action != "send");
        let posts = posts.lock().unwrap();
        if action == "send" {
            assert_eq!(posts.len(), 1);
            assert_eq!(posts[0]["text"], "Reviewed reply");
        } else {
            assert!(posts.is_empty());
        }
        server.abort();
    }
}
