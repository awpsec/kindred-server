//! Owner actions that don't need a bot desktop. A device URL is returned only
//! to the owner's explicit Open request. It never enters a tool argument,
//! model reply, database row, notification, or chat history.
use crate::{
    db::{self, Bot, Run},
    runtime::{self, App},
    secret_entry, vm,
};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    sync::{LazyLock, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

const WINDOW: Duration = Duration::from_secs(10 * 60);
const OPEN: &str = "device_link";
const HOST: &str = "login.tailscale.com";
pub(crate) const LINK_PREFIX: &str = "https://login.tailscale.com/a/";
const PROBE: &str = "/usr/bin/tailscale status --json --peers=false";
// The standard bot image runs as a non-root user with noninteractive VM
// administration. Never prompt the owner for an OS password.
const BEGIN: &str = "sudo -n /usr/bin/tailscale up --timeout=5s";

// Only request a URL for a logged-out machine. Do not log out, force reauth,
// select a different account or reset an existing configuration.
enum Device {
    Ready,
    NeedsLogin(Option<String>),
    Pending,
    Stopped,
    Unavailable,
}

fn link(text: &str) -> Option<String> {
    let key = text.strip_prefix(LINK_PREFIX)?;
    ((8..=256).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
    .then(|| text.to_owned())
}

fn status(text: &str) -> Device {
    // The guest prefixes stdout with a command receipt. Parse only the JSON
    // status object. A process exit code is not evidence of sign-in.
    let Some(start) = text.find('{') else {
        return Device::Unavailable;
    };
    let Some(Ok(value)) = serde_json::Deserializer::from_str(&text[start..])
        .into_iter::<Value>()
        .next()
    else {
        return Device::Unavailable;
    };
    match value["BackendState"].as_str() {
        Some("Running") if value["Self"]["Online"] == true => Device::Ready,
        Some("NeedsLogin") => match value["AuthURL"].as_str() {
            None | Some("") => Device::NeedsLogin(None),
            Some(url) => match link(url) {
                Some(url) => Device::NeedsLogin(Some(url)),
                None => Device::Unavailable,
            },
        },
        Some("Starting" | "Running" | "NeedsMachineAuth") => Device::Pending,
        Some("Stopped") => Device::Stopped,
        _ => Device::Unavailable,
    }
}

trait Guest {
    async fn command(&self, command: &'static str) -> String;
}

impl Guest for App {
    async fn command(&self, command: &'static str) -> String {
        let Ok(Ok(reply)) = tokio::time::timeout(
            Duration::from_secs(12),
            vm::guest(&self.config.vm, "guest_exec", json!({"command":command})),
        )
        .await
        else {
            return String::new();
        };
        reply["text"].as_str().unwrap_or_default().to_owned()
    }
}

async fn open_device(
    guest: &impl Guest,
    started: &mut bool,
    pending: impl Fn() -> bool,
) -> Result<Value> {
    let url = match status(&guest.command(PROBE).await) {
        Device::Ready => return Ok(json!({"connected":true})),
        Device::NeedsLogin(Some(url)) => url,
        Device::NeedsLogin(None) if !*started => {
            ensure!(pending(), "Sign-in cancelled");
            *started = true;
            let result = guest.command(BEGIN).await;
            if let Some(url) = result.lines().find_map(|line| link(line.trim())) {
                url
            } else {
                match status(&guest.command(PROBE).await) {
                    Device::Ready => return Ok(json!({"connected":true})),
                    Device::NeedsLogin(Some(url)) => url,
                    _ => bail!(
                        "Tailscale did not issue a link. Check the bot VM’s Tailscale service and permissions."
                    ),
                }
            }
        }
        Device::Stopped => {
            bail!("Tailscale is stopped on the bot VM. Its existing connection was left alone.")
        }
        Device::Unavailable => bail!(
            "Kindred couldn’t read Tailscale status on the bot VM. Check that it’s installed and running."
        ),
        _ => bail!(
            "Tailscale is waiting for the VM to connect or for admin approval. No new sign-in was started."
        ),
    };
    Ok(json!({"url":url}))
}

// Only the original live tool call may open the sign-in flow. Restart,
// cancellation and resolution all invalidate the rendezvous.
type OpenRequest = oneshot::Sender<Result<Value>>;
static WAITERS: LazyLock<Mutex<HashMap<String, mpsc::Sender<OpenRequest>>>> =
    LazyLock::new(Default::default);
struct Registration(String);
impl Drop for Registration {
    fn drop(&mut self) {
        WAITERS.lock().unwrap().remove(&self.0);
    }
}

fn waiting(app: &App, id: &str, card: &Value, input: &Value) -> Result<()> {
    ensure!(
        card["status"] == "pending"
            && card["id"] == id
            && card["run_id"] == input["run_id"]
            && card["bot_id"] == input["bot_id"],
        "This sign-in request is no longer available"
    );
    let run = app.db.run(card["run_id"].as_str().unwrap_or(""))?;
    ensure!(
        run.status == "awaiting_user"
            && run.bot_id == card["bot_id"]
            && !app.db.pushed_followups_pending(&run.id)?
            && db::now() < card["created"].as_i64().unwrap_or_default() + WINDOW.as_secs() as i64,
        "This sign-in request expired"
    );
    Ok(())
}

pub async fn open(app: &App, id: &str, input: &Value) -> Result<Value> {
    let card = secret_entry::record(&app.db.0.lock().unwrap(), id)?;
    waiting(app, id, &card, input)?;
    ensure!(card["interaction"] == OPEN, "This step has no sign-in link");
    let (tx, rx) = oneshot::channel();
    WAITERS
        .lock()
        .unwrap()
        .get(id)
        .ok_or_else(|| anyhow::anyhow!("This request expired"))?
        .try_send(tx)
        .map_err(|_| anyhow::anyhow!("Sign-in is already opening"))?;
    rx.await
        .map_err(|_| anyhow::anyhow!("This request expired"))?
}

pub fn respond(app: &App, id: &str, card: &Value, input: &Value) -> Result<Value> {
    waiting(app, id, card, input)?;
    let next = match input["action"].as_str() {
        Some("decline") => "declined",
        Some("confirm") if card["interaction"] == "push" => "confirmed",
        _ => bail!("Invalid sign-in response"),
    };
    ensure!(
        secret_entry::finish(&app.db, id, "pending", next)?,
        "This step has already ended"
    );
    secret_entry::record(&app.db.0.lock().unwrap(), id)
}

fn login_command(args: &Value) -> bool {
    let command = args["command"].as_str().unwrap_or("");
    command
        .split("tailscale")
        .skip(1)
        .any(|part| matches!(part.split_whitespace().next(), Some("login" | "up")))
}

fn wants_link(prompt: &str) -> bool {
    let p = prompt.to_ascii_lowercase();
    let p = p.replace("tail scale", "tailscale");
    p.contains("tailscale")
        && [
            "vm",
            "login",
            "log in",
            "auth",
            "sign",
            "connect",
            "your computer",
        ]
        .iter()
        .any(|hint| p.contains(hint))
        && p.split(|c: char| !c.is_ascii_alphanumeric())
            .any(|word| matches!(word, "link" | "url"))
        && !p.contains("documentation")
        && !p.contains("docs")
        && (!p.contains("take over") && !p.contains("takeover")
            || [
                "no takeover",
                "without a takeover",
                "instead of a takeover",
                "don't ask me to take over",
                "don’t ask me to take over",
                "do not ask me to take over",
            ]
            .iter()
            .any(|word| p.contains(word)))
}

pub fn device(auth: &Value) -> bool {
    auth["method"] == OPEN
        && auth["service"]
            .as_str()
            .is_some_and(|s| s.trim().eq_ignore_ascii_case("tailscale"))
}

// Older agents can request a desktop sign-in even when the owner explicitly
// asked for a VM login link. Translate only that handoff. Other services and
// unrelated screen tasks keep their normal routing.
pub fn owner_action(app: &App, run: &Run, name: &str, args: &Value) -> Result<Option<Value>> {
    let auth = &args["authentication"];
    let action = name == "request_user_action";
    if action && !auth.is_null() {
        crate::user_tasks::validate_authentication(auth)?;
        if device(auth) {
            return Ok(Some(auth.clone()));
        }
    }
    let shell = name == "guest_exec" && login_command(args);
    if !action && name != "request_secret" && !shell {
        return Ok(None);
    }
    let service = auth["service"]
        .as_str()
        .or_else(|| args["service"].as_str())
        .unwrap_or("")
        .trim();
    let named = service.eq_ignore_ascii_case("tailscale");
    let mentioned = ["title", "instructions", "reason"].iter().any(|k| {
        args[*k]
            .as_str()
            .is_some_and(|s| s.to_ascii_lowercase().contains("tailscale"))
    });
    let related = shell || named || service.is_empty();
    if related {
        let steering = app.db.steered_texts(&run.id)?;
        let latest = steering.last().map(String::as_str).unwrap_or(&run.prompt);
        if wants_link(latest) {
            let previous:bool=app.db.0.lock().unwrap().query_row(
                "SELECT EXISTS(SELECT 1 FROM secret_requests WHERE run_id=? AND json_extract(body,'$.interaction')='device_link')",
                [&run.id],|r|r.get(0))?;
            if !previous {
                if action && (named || mentioned) {
                    return Ok(Some(json!({"method":OPEN,"service":"Tailscale"})));
                }
                if shell
                    || name == "request_secret"
                    || args["title"]
                        .as_str()
                        .is_some_and(|t| t.to_ascii_lowercase().contains("sign in"))
                {
                    bail!(
                        "The owner requested a Tailscale link for this VM. Use request_user_action with authentication={{\"method\":\"device_link\",\"service\":\"Tailscale\"}}. Do not ask for credentials, run a login command or open the VM desktop."
                    );
                }
            } else if named || mentioned || shell {
                bail!(
                    "The Tailscale request already ended. Respect its outcome and continue independent work."
                );
            }
        }
    }
    Ok((action && auth["method"] == "push").then(|| auth.clone()))
}

pub fn protect_output(result: &mut Value) {
    if result["text"]
        .as_str()
        .is_some_and(|s| s.contains(LINK_PREFIX))
    {
        result["text"] = json!(
            "A private Tailscale sign-in link was withheld. Use request_user_action with method device_link and service Tailscale to let the owner open it."
        );
    }
}

pub async fn request(app: &App, bot: &Bot, run: &Run, auth: &Value) -> Result<Value> {
    let browser = device(auth);
    ensure!(
        browser || auth["method"] == "push",
        "Device links currently support Tailscale on the bot VM. Do not substitute takeover or collect a password."
    );
    app.desktop_sessions.release(&run.id);
    if browser {
        ensure!(
            run.chat_id == format!("dm-{}", bot.id),
            "Start VM sign-in in the bot's private conversation."
        );
        crate::provider_retry::require_certain_guest_effect(app, run)?;
        let review = json!({"command":format!("{PROBE}\n# Only after you choose Open Tailscale and only if signed out without a link\n{BEGIN}\n# Check status until connected or skipped\n{PROBE}"),"action_scope":"external","title":"Sign in to Tailscale on the bot VM"});
        if !runtime::approve(app, bot, run, "guest_exec", &review).await? {
            bail!("VM sign-in was declined. Do not request another sign-in or takeover.");
        }
    }
    let body = if browser {
        json!({"interaction":OPEN,"title":"Connect the bot VM to Tailscale","service":"Tailscale","host":HOST})
    } else {
        json!({"interaction":"push","title":format!("Approve sign-in to {}",auth["service"].as_str().unwrap_or("")),"service":auth["service"],"destination":auth["destination"]})
    };
    await_owner(app, run, body, app).await
}

async fn await_owner(app: &App, run: &Run, body: Value, guest: &impl Guest) -> Result<Value> {
    let id = db::id();
    let (tx, mut rx) = mpsc::channel(1);
    WAITERS.lock().unwrap().insert(id.clone(), tx);
    let _registration = Registration(id.clone());
    secret_entry::begin(app, run, &id, &body)?;
    let start = Instant::now();
    let pending = || {
        !app.db.cancelled(&run.id)
            && app.db.pushed_followups_pending(&run.id).is_ok_and(|p| !p)
            && start.elapsed() < WINDOW
            && secret_entry::record(&app.db.0.lock().unwrap(), &id)
                .is_ok_and(|c| c["status"] == "pending")
    };
    let mut started = false;
    let mut check_at = None;
    loop {
        if app.db.cancelled(&run.id) || app.db.pushed_followups_pending(&run.id)? {
            secret_entry::finish(&app.db, &id, "pending", "cancelled")?;
            bail!("Sign-in cancelled. Stop this step and respect the latest message.");
        }
        let state = secret_entry::record(&app.db.0.lock().unwrap(), &id)?;
        match state["status"].as_str() {
            Some("verified") => {
                return Ok(
                    json!({"text":"Tailscale reports the bot VM is online. No desktop handoff occurred. Verify any specific account or destination still required and continue the authorized work."}),
                );
            }
            Some("confirmed") => {
                return Ok(
                    json!({"text":"The person reports approving the phone prompt. Verify fresh service state before proceeding. Continue the original task once verified."}),
                );
            }
            Some("pending") => {}
            _ => bail!(
                "This step was skipped or ended. Do not request it again or substitute a takeover. Continue independent work."
            ),
        }
        if start.elapsed() >= WINDOW {
            secret_entry::finish(&app.db, &id, "pending", "expired")?;
            bail!("The sign-in request expired without verification.");
        }
        tokio::select! {
            Some(answer) = rx.recv() => {
                if answer.is_closed() {continue;}
                let reply=open_device(guest,&mut started,||!answer.is_closed() && pending()).await;
                if !pending() { continue; }
                if reply.as_ref().is_ok_and(|r| r["connected"]==true) {
                    secret_entry::finish(&app.db,&id,"pending","verified")?;
                } else if reply.is_ok() {
                    app.db.0.lock().unwrap().execute("UPDATE secret_requests SET body=json_set(body,'$.opened',json('true')) WHERE id=? AND status='pending'",[&id])?;
                    check_at=Some(Instant::now()+Duration::from_secs(4));
                }
                let _=answer.send(reply);
            }
            _ = tokio::time::sleep(Duration::from_millis(300)) => {
                if check_at.is_some_and(|deadline|Instant::now()>=deadline) {
                    if matches!(status(&guest.command(PROBE).await),Device::Ready) && pending() {
                        secret_entry::finish(&app.db,&id,"pending","verified")?;
                    }
                    check_at=Some(Instant::now()+Duration::from_secs(4));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{app, bot};
    use std::collections::VecDeque;
    use std::sync::Arc;
    use tokio::time::timeout;
    const LINK: &str = "https://login.tailscale.com/a/fixtureonly123";
    const WAITING: &str = r#"{"BackendState":"NeedsLogin","AuthURL":""}"#;
    const READY: &str = r#"{"BackendState":"Running","Self":{"Online":true}}"#;

    struct Fake(Mutex<VecDeque<(&'static str, String)>>);
    impl Guest for Fake {
        async fn command(&self, command: &'static str) -> String {
            let (expected, result) = self
                .0
                .lock()
                .unwrap()
                .pop_front()
                .expect("Unexpected VM command");
            assert_eq!(command, expected);
            result
        }
    }
    fn fake(calls: &[(&'static str, &str)]) -> Fake {
        Fake(Mutex::new(
            calls.iter().map(|(k, v)| (*k, v.to_string())).collect(),
        ))
    }
    fn setup() -> (Arc<App>, Bot, Run) {
        let app = app();
        let bot = bot(&app.db, "codex");
        app.db
            .queue(
                &bot.id,
                "Please send the Tailscale sign-in link for your VM",
                0,
            )
            .unwrap();
        let run = app.db.claim_bot(&bot.id).unwrap().unwrap();
        (app, bot, run)
    }
    async fn card(app: &App, run: &Run) -> Value {
        timeout(Duration::from_secs(4), async {
            loop {
                let id = app.db.0.lock().unwrap().query_row(
                    "SELECT id FROM secret_requests WHERE run_id=?",
                    [&run.id],
                    |r| r.get::<_, String>(0),
                );
                if let Ok(id) = id {
                    return secret_entry::record(&app.db.0.lock().unwrap(), &id).unwrap();
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap()
    }
    #[test]
    fn explicit_medium_and_strict_service() {
        assert!(wants_link(
            "Pop the Tail scale auth on your VM and give me the link"
        ));
        assert!(!wants_link("Link to the Tailscale login docs"));
        assert!(wants_link(
            "Give me the Tailscale link for your VM without a takeover"
        ));
        assert!(!wants_link(
            "Let me take over to open that Tailscale sign-in link"
        ));
        assert!(link(LINK).is_some());
        for value in [
            "https://login.tailscale.com.evil.invalid/a/fixtureonly123",
            "https://login.tailscale.com/a/../admin/page",
            "https://login.tailscale.com/a/fixtureonly123?other",
            "http://login.tailscale.com/a/fixtureonly123",
            "https://login.tailscale.com@evil.invalid/a/fixtureonly123",
        ] {
            assert!(link(value).is_none());
        }
        for auth in [
            json!({"method":"device_link","service":"Other"}),
            json!({"method":"device_link","service":"Tailscale","url":LINK}),
        ] {
            assert!(crate::user_tasks::validate_authentication(&auth).is_err());
        }
        assert!(!matches!(
            status(r#"{"BackendState":"Running","Self":{"Online":false}}"#),
            Device::Ready
        ));
    }

    #[tokio::test]
    async fn misplaced_link_is_withheld_before_tool_history() {
        let (app, bot, run) = setup();
        let mut result = json!({"text":format!("To authenticate, visit: {LINK}"),"exit_code":1});
        protect_output(&mut result);
        assert!(!result.to_string().contains(LINK));
        assert_eq!(result["exit_code"], 1);
        let rejected = runtime::call_tool(
            &app,
            &bot,
            &run,
            "request_user_action",
            json!({"title":"Sign in","instructions":LINK}),
        )
        .await
        .unwrap();
        assert_eq!(rejected["failed"], true);
        assert!(
            !serde_json::to_string(&app.db.events(&run.id).unwrap())
                .unwrap()
                .contains(LINK)
        );
    }

    #[tokio::test]
    async fn no_auto_reauth_no_blind_restart_and_no_action_after_skip() {
        assert_eq!(
            open_device(&fake(&[(PROBE, READY)]), &mut false, || true)
                .await
                .unwrap()["connected"],
            true
        );
        for value in [
            r#"{"BackendState":"Stopped"}"#,
            r#"{"BackendState":"NeedsLogin","AuthURL":"https://wrong.invalid"}"#,
            "invalid",
        ] {
            assert!(
                open_device(&fake(&[(PROBE, value)]), &mut false, || true)
                    .await
                    .is_err()
            );
        }
        assert!(
            open_device(&fake(&[(PROBE, WAITING)]), &mut true, || true)
                .await
                .is_err()
        );
        assert!(
            open_device(&fake(&[(PROBE, WAITING)]), &mut false, || false)
                .await
                .is_err()
        );
        let prior = json!({"BackendState":"NeedsLogin","AuthURL":LINK}).to_string();
        assert_eq!(
            open_device(&fake(&[(PROBE, &prior)]), &mut false, || true)
                .await
                .unwrap()["url"],
            LINK
        );
    }

    #[tokio::test]
    async fn opens_only_for_owner_and_resumes_only_when_online() {
        let (app, _, run) = setup();
        let worker = {
            let a = app.clone();
            let r = run.clone();
            tokio::spawn(async move {
                let guest = fake(&[
                    (PROBE, WAITING),
                    (BEGIN, &format!("To authenticate, visit:\n  {LINK}\n")),
                    (PROBE, READY),
                ]);
                let result = await_owner(
                    &a,
                    &r,
                    json!({"interaction":OPEN,"title":"Sign in"}),
                    &guest,
                )
                .await
                .unwrap();
                assert!(guest.0.lock().unwrap().is_empty());
                result
            })
        };
        let metadata = card(&app, &run).await;
        let id = metadata["id"].as_str().unwrap();
        let body = json!({"action":"open","bot_id":run.bot_id,"run_id":run.id});
        let mut wrong = body.clone();
        wrong["run_id"] = json!("another");
        assert!(open(&app, id, &wrong).await.is_err());
        let mut confirm = body.clone();
        confirm["action"] = json!("confirm");
        assert!(secret_entry::submit(&app, id, &confirm).is_err());
        assert_eq!(open(&app, id, &body).await.unwrap()["url"], LINK);
        assert_eq!(app.db.run(&run.id).unwrap().status, "awaiting_user");
        assert!(app.db.pending_user_task(&run.id).unwrap().is_none());
        let result = timeout(Duration::from_secs(8), worker)
            .await
            .unwrap()
            .unwrap();
        assert!(result["text"].as_str().unwrap().contains("online"));
        assert_eq!(app.db.run(&run.id).unwrap().status, "running");
        assert!(!app.db.handoff_needs_observation(&run.id).unwrap());
        assert!(open(&app, id, &body).await.is_err());
        let logs:String=app.db.0.lock().unwrap().query_row("SELECT group_concat(body) FROM (SELECT body FROM events UNION ALL SELECT body FROM chat_messages UNION ALL SELECT body FROM secret_requests)",[],|r|r.get(0)).unwrap();
        assert!(!logs.contains("fixtureonly123") && !result.to_string().contains("fixtureonly123"));
    }

    #[tokio::test]
    async fn legacy_takeover_is_redirected_and_skipping_never_starts_vm() {
        let (app, mut bot, run) = setup();
        bot.approval_mode = "full".into();
        app.db.save_bot(&bot).unwrap();
        for name in ["request_secret", "guest_exec"] {
            let result = runtime::call_tool(
                &app,
                &bot,
                &run,
                name,
                json!({"title":"Sign in","instructions":"Log in","command":"tailscale up"}),
            )
            .await
            .unwrap();
            assert!(
                result["failed"] == true
                    && result["text"].as_str().unwrap().contains("device_link")
            );
        }
        let worker = {
            let a = app.clone();
            let r = run.clone();
            tokio::spawn(async move {
                runtime::call_tool(
                    &a,
                    &bot,
                    &r,
                    "request_user_action",
                    json!({
                        "title":"Sign in to Tailscale","instructions":"Take over the VM",
                        "authentication":{"service":"Tailscale","method":"signin"}
                    }),
                )
                .await
                .unwrap()
            })
        };
        let metadata = card(&app, &run).await;
        let id = metadata["id"].as_str().unwrap();
        assert_eq!(metadata["interaction"], OPEN);
        let decline = json!({"action":"decline","bot_id":run.bot_id,"run_id":run.id});
        secret_entry::submit(&app, id, &decline).unwrap();
        assert_eq!(worker.await.unwrap()["failed"], true);
        assert!(
            owner_action(
                &app,
                &run,
                "request_user_action",
                &json!({"authentication":{"method":"signin","service":"GitHub"}})
            )
            .unwrap()
            .is_none()
        );
        assert!(app.db.user_tasks().unwrap().is_empty());
        assert_eq!(app.db.run(&run.id).unwrap().status, "running");
    }

    #[tokio::test]
    async fn denied_approval_starts_neither_sign_in_nor_takeover() {
        let (app, mut bot, run) = setup();
        bot.approval_mode = "ask".into();
        app.db.save_bot(&bot).unwrap();
        let worker = {
            let a = app.clone();
            let r = run.clone();
            tokio::spawn(async move {
                runtime::call_tool(
                    &a,
                    &bot,
                    &r,
                    "request_user_action",
                    json!({
                        "title":"Sign in to Tailscale","instructions":"Check the device",
                        "authentication":{"service":"Tailscale","method":OPEN}
                    }),
                )
                .await
                .unwrap()
            })
        };
        let approval = timeout(Duration::from_secs(4), async {
            loop {
                if let Some(a) = app.db.approvals().unwrap().pop() {
                    break a;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(approval["tool"], "guest_exec");
        assert!(approval.to_string().contains("tailscale up"));
        app.db
            .decide(approval["id"].as_str().unwrap(), false)
            .unwrap();
        let result = timeout(Duration::from_secs(3), worker)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result["failed"], true);
        assert!(result["text"].as_str().unwrap().contains("declined"));
        assert!(app.db.user_tasks().unwrap().is_empty());
        assert!(
            !app.db
                .events(&run.id)
                .unwrap()
                .iter()
                .any(|e| e["kind"] == "secret_request")
        );
    }

    #[test]
    fn private_prompt_and_notification_share_the_helpers_direct_chat() {
        let (app, _, parent) = setup();
        let helper = bot(&app.db, "codex");
        let child = app
            .db
            .chat_handoff(&parent, &helper.id, "Help with a task")
            .unwrap();
        app.db
            .0
            .lock()
            .unwrap()
            .execute("UPDATE runs SET status='running' WHERE id=?", [&child])
            .unwrap();
        let run = app.db.run(&child).unwrap();
        let dm = format!("dm-{}", helper.id);
        assert_ne!(run.chat_id, dm);
        let id = db::id();
        secret_entry::begin(
            &app,
            &run,
            &id,
            &json!({"interaction":"push","title":"Check your device","service":"Fixture"}),
        )
        .unwrap();
        let seq = app
            .db
            .events(&child)
            .unwrap()
            .into_iter()
            .find(|e| e["kind"] == "secret_request")
            .unwrap()["seq"]
            .as_i64()
            .unwrap();
        let target = app.db.notification_target(&seq.to_string()).unwrap();
        assert_eq!(target["request_id"], id);
        assert_eq!(target["chat_id"], dm);
        let items = app.db.notifications(Some(seq - 1)).unwrap();
        assert_eq!(items["items"][0]["chat_id"], dm);
        assert_eq!(items["items"][0]["body"], "Check your device");
        assert!(
            app.db
                .chat_messages(&dm)
                .unwrap()
                .iter()
                .any(|row| row["secret_request"]["id"] == id)
        );
        assert!(
            !app.db
                .chat_messages(&run.chat_id)
                .unwrap()
                .iter()
                .any(|row| row["secret_request"]["id"] == id)
        );
        secret_entry::finish(&app.db, &id, "pending", "declined").unwrap();
        assert_eq!(
            app.db.notification_target(&seq.to_string()).unwrap()["status"],
            "declined"
        );
    }

    #[tokio::test]
    async fn phone_confirmation_uses_no_desktop_or_code_entry() {
        let (app, bot, mut run) = setup();
        run.prompt = "Approve the phone prompt".into();
        let worker = {
            let a = app.clone();
            let r = run.clone();
            let b = bot.clone();
            tokio::spawn(async move {
                runtime::call_tool(&a,&b,&r,"request_user_action",json!({"title":"Confirm","instructions":"Check phone","authentication":{"method":"push","service":"Example"}})).await.unwrap()
            })
        };
        let metadata = card(&app, &run).await;
        assert_eq!(metadata["interaction"], "push");
        secret_entry::submit(
            &app,
            metadata["id"].as_str().unwrap(),
            &json!({"action":"confirm","run_id":run.id,"bot_id":bot.id}),
        )
        .unwrap();
        assert!(
            worker.await.unwrap()["text"]
                .as_str()
                .unwrap()
                .contains("Verify fresh")
        );
        assert!(!app.db.handoff_needs_observation(&run.id).unwrap());
    }
}
