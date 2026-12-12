use super::Session;
use crate::{
    connector_policy,
    db::Bot,
    mail_watch::{control, monitor_accounts, queue_pending, read_message, save_watch},
    rpc::Rpc,
    runtime::Shared,
};
use serde_json::{Value, json};
use std::{path::PathBuf, time::Instant};

// Model the app-server protocol, including a multiplexed Gmail app where the
// selected mailbox differs from the runtime's default link. No model turns.
const PEER: &str = r#"
import json, re, sys
mode, log = sys.argv[1:]
links = [dict(link_id='link-'+name, link_name=name.title(),
              profile_id='profile-'+name, profile_name=name.title(),
              profile_email=name+'@example.test') for name in ('home', 'work', 'shared')]
selector = dict(type='string', description='Select a link_id from these accounts.\n'+json.dumps(links))
def schema(name, **fields):
    props = {k: dict(type=v) for k,v in fields.items()}
    props['link_id'] = selector
    required = ['link_id'] + (['message_id'] if name=='read_email' else [])
    return dict(name='gmail.'+name,
                inputSchema=dict(type='object', properties=props, required=required),
                annotations=dict(readOnlyHint=True),
                _meta=dict(connector_id='app-mail', link_id='link-home'))
tools = [schema('get_profile'),
         schema('search_email_ids', query='string', label_ids='array',
                max_results='integer', next_page_token='string'),
         schema('read_email', message_id='string', format='string')]
polls = 0
for line in sys.stdin:
    frame = json.loads(line)
    method, p = frame['method'], frame.get('params', {})
    if method == 'initialize': result = {}
    elif method == 'initialized': continue
    elif method == 'account/read':
        result = dict(account=dict(type='chatgpt', email='fixture@example.test'))
    elif method == 'thread/start':
        assert p['ephemeral']
        result = dict(thread=dict(id='aux'))
    elif method == 'app/installed':
        result = dict(apps=[dict(id='app-mail', runtimeName='Gmail', enabled=True, callable=True)])
    elif method == 'app/read':
        summaries = [dict(name=t['name'][6:], isEnabled=True, isReadOnly=True) for t in tools]
        result = dict(apps=[dict(id='app-mail', name='Gmail', toolSummaries=summaries)])
    elif method == 'mcpServerStatus/list':
        result = dict(data=[dict(name='codex_apps', runtimeStatus='connected', authStatus='oAuth',
                                 tools={t['name']:t for t in tools})], nextCursor=None)
    elif method == 'config/read': result = dict(config={})
    elif method == 'configRequirements/read': result = dict(requirements=None)
    elif method == 'mcpServer/tool/call':
        tool, a = p['tool'], p['arguments']
        with open(log, 'a') as f: print(tool, file=f)
        assert p['threadId']=='aux' and p['server']=='codex_apps'
        assert a['link_id']=='link-work'
        failed = False
        if tool == 'gmail.get_profile':
            email = 'home@example.test' if mode=='wrong-mailbox' else 'work@example.test'
            data = dict(id='profile-work', email=email)
            if mode=='relinked':
                links[1]['link_id'] = 'link-reconnected'
                selector['description'] = json.dumps(links)
        elif tool == 'gmail.search_email_ids':
            assert a['label_ids']==['INBOX'] and a['max_results']==100
            assert re.search(r'\bafter:\d+\b', a['query'])
            if mode=='delayed':
                assert a['query']=='after:1000'
            if 'next_page_token' not in a:
                polls += 1
                data = (dict(message_ids=[]) if mode=='normal' and polls==1 else
                        dict(message_ids=['abc123'], next_page_token='next'))
            else:
                assert a['next_page_token']=='next'
                failed = mode=='broken-page'
                data = dict(message_ids=['abc123', 'def456'], next_page_token=None)
        elif tool == 'gmail.read_email':
            assert a['message_id']=='def456' and a['format']=='full'
            data = dict(id='wrong' if mode=='wrong-id' else 'def456', thread_id='thread456', label_ids=['INBOX'],
                        display_url='https://mail.google.com/mail/u/work/#inbox/def456',
                        payload=dict(mime_type='text/plain', body=dict(content='Synthetic body.'),
                                     headers=[dict(name='Subject', value='Work update')]))
        else: raise AssertionError(tool)
        result = dict(content=[dict(type='text', text=json.dumps(data))],
                      structuredContent=data, isError=failed)
    else: raise AssertionError('Unexpected RPC: '+method)
    print(json.dumps(dict(id=frame['id'], result=result)), flush=True)
"#;

struct Calls(PathBuf);

impl Calls {
    fn tools(&self) -> Vec<String> {
        std::fs::read_to_string(&self.0)
            .unwrap()
            .lines()
            .map(String::from)
            .collect()
    }
}
impl Drop for Calls {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

async fn fixture(mode: &str) -> (Shared, Bot, Value, Calls) {
    let app = crate::tests::app();
    let mut bot = crate::tests::bot(&app.db, "codex");
    bot.approval_mode = "full".into();
    app.db.save_bot(&bot).unwrap();
    let log = Calls(std::env::temp_dir().join(format!("kindred-gmail-{}", crate::db::id())));
    let mut command = tokio::process::Command::new("python3");
    command.args(["-u", "-c", PEER, mode]).arg(&log.0);
    let mut rpc = Rpc::spawn(command).await.unwrap();
    let thread = super::super::auxiliary(&mut rpc).await.unwrap();
    let inv = super::super::inventory(&mut rpc, &thread).await.unwrap();
    connector_policy::catalogue_slot(
        &app.db,
        "codex-account",
        "",
        inv["account_key"].as_str().unwrap(),
        &inv["connections"],
    )
    .unwrap();
    app.codex_mail.lock().await.insert(
        String::new(),
        Session {
            rpc,
            thread,
            used: Instant::now(),
            opened: Instant::now(),
        },
    );

    let accounts = monitor_accounts(&app, Some(&bot.id)).unwrap();
    assert_eq!(accounts.len(), 3, "{accounts:?}");
    let work = accounts
        .iter()
        .find(|a| a["email"] == "work@example.test")
        .unwrap();
    assert_eq!(work["status"], "connected");
    assert_eq!(work["source"], "codex");
    assert_eq!(work["bot_ids"], json!([bot.id]));
    let input = serde_json::from_value(json!({
        "bot_id":bot.id, "account_id":work["id"], "name":"Work inbox",
        "instructions":"Alert me when a customer needs a response."
    }))
    .unwrap();
    let watch = save_watch(&app, input).await.unwrap();
    assert_eq!(log.tools(), ["gmail.get_profile"]);
    (app, bot, watch, log)
}

async fn poll(app: &Shared, bot: &Bot, watch: &Value) -> Value {
    control(app, Some(&bot.id), watch["id"].as_str().unwrap(), "run_now")
        .await
        .unwrap()
}

#[tokio::test]
async fn codex_gmail_checks_are_turnless_and_reads_are_scoped_to_the_chosen_inbox_and_run() {
    let (app, bot, watch, log) = fixture("normal").await;
    assert_eq!(watch["status"], "fast", "{watch}");
    assert_eq!(watch["mailbox"], "work@example.test");

    // An empty first search leaves no run. Later pages overlap and repeated
    // searches return the same message IDs even after the bot has finished.
    let empty = poll(&app, &bot, &watch).await;
    assert_eq!(empty["status"], "fast", "{empty}");
    queue_pending(&app.db).unwrap();
    assert!(app.db.runs(None).unwrap().is_empty());
    let found = poll(&app, &bot, &watch).await;
    assert_eq!(found["status"], "fast", "{found}");
    queue_pending(&app.db).unwrap();
    let run = app.db.claim_bot(&bot.id).unwrap().unwrap();
    for id in ["abc123", "def456"] {
        let key = format!(r#""message_id":"{id}""#);
        assert_eq!(run.prompt.matches(&key).count(), 1);
    }
    let before = log.tools();
    let other = crate::tests::bot(&app.db, "openrouter");
    assert!(monitor_accounts(&app, Some(&other.id)).unwrap().is_empty());
    let mut wrong_bot = app.db.run(&run.id).unwrap();
    wrong_bot.bot_id = other.id;
    assert!(read_message(&app, &wrong_bot, "def456").await.is_err());
    assert!(read_message(&app, &run, "unassigned").await.is_err());
    assert_eq!(log.tools(), before);

    let result = read_message(&app, &run, "def456").await.unwrap();
    let message: Value = serde_json::from_str(result["text"].as_str().unwrap()).unwrap();
    assert_eq!(message["message_id"], "def456");
    assert_eq!(message["thread_id"], "thread456");
    assert_eq!(
        message["display_url"],
        "https://mail.google.com/mail/u/work/#inbox/def456"
    );
    assert_eq!(message["headers"][0]["value"], "Work update");
    assert_eq!(message["text"].as_str().unwrap().trim(), "Synthetic body.");
    assert_eq!(
        &log.tools()[before.len()..],
        ["gmail.get_profile", "gmail.read_email"]
    );
    app.db.finish(&run.id, "completed", "", "").unwrap();
    assert!(read_message(&app, &run, "def456").await.is_err());

    let repeated = poll(&app, &bot, &watch).await;
    assert_eq!(repeated["status"], "fast", "{repeated}");
    queue_pending(&app.db).unwrap();
    assert_eq!(app.db.runs(None).unwrap().len(), 1);
    assert_eq!(
        log.tools()
            .iter()
            .filter(|t| *t == "gmail.search_email_ids")
            .count(),
        5
    );
}

#[tokio::test]
async fn codex_gmail_rejects_an_unexpected_mailbox_before_search() {
    let (_, _, watch, _) = fixture("wrong-mailbox").await;
    assert_eq!(watch["status"], "error", "{watch}");
}

#[tokio::test]
async fn codex_gmail_failed_second_page_commits_neither_receipts_nor_cursor() {
    let (app, bot, watch, log) = fixture("broken-page").await;
    assert_eq!(watch["status"], "fast", "{watch}");
    let failed = poll(&app, &bot, &watch).await;
    assert_eq!(failed["status"], "error", "{failed}");
    assert_eq!(failed["history_id"], watch["history_id"]);
    assert_eq!(failed["checked_at"], watch["checked_at"]);
    assert_eq!(
        log.tools()
            .iter()
            .filter(|t| *t == "gmail.search_email_ids")
            .count(),
        2
    );
    let receipts: i64 = app
        .db
        .0
        .lock()
        .unwrap()
        .query_row("SELECT count(*) FROM mail_receipts", [], |row| row.get(0))
        .unwrap();
    assert_eq!(receipts, 0);
}

#[tokio::test]
async fn codex_gmail_revalidates_the_link_even_on_a_reused_session() {
    let (app, bot, watch, log) = fixture("relinked").await;
    assert_eq!(watch["status"], "fast", "{watch}");
    let failed = poll(&app, &bot, &watch).await;
    assert_eq!(failed["status"], "error", "{failed}");
    assert_eq!(log.tools(), ["gmail.get_profile"]);
}

#[tokio::test]
async fn codex_gmail_honors_a_revoked_grant_before_the_next_poll() {
    let (app, bot, watch, log) = fixture("normal").await;
    assert_eq!(watch["status"], "fast", "{watch}");
    let inv = connector_policy::inventory(&app, &bot).unwrap();
    connector_policy::save_settings(
        &app,
        &bot.id,
        &json!({
            "request":"permission", "origin":"codex-account", "always_allow":false,
            "account_key":inv["provider_account_key"],
            "connector_key":inv["provider_connections"][0]["connector_key"]
        }),
    )
    .unwrap();
    assert!(monitor_accounts(&app, Some(&bot.id)).unwrap().is_empty());
    let settings = monitor_accounts(&app, None).unwrap();
    assert_eq!(settings.len(), 3);
    assert!(
        settings
            .iter()
            .all(|a| a["status"] == "disconnected" && a["bot_ids"] == json!([]))
    );
    let failed = poll(&app, &bot, &watch).await;
    assert_eq!(failed["status"], "error", "{failed}");
    assert_eq!(log.tools(), ["gmail.get_profile"]);
}

#[tokio::test]
async fn codex_gmail_first_search_starts_at_activation_after_a_delayed_profile() {
    let (app, _, watch, _log) = fixture("delayed").await;
    let mut w: crate::mail_watch::Watch = serde_json::from_value(watch).unwrap();
    w.since = 1000;
    w.history_id.clear();
    let (cursor, ids) = super::changes(&app, &mut w, 1600).await.unwrap();
    assert_eq!(cursor, "1000");
    assert!(ids.is_empty());
    w.history_id = cursor;
    w.checked_at = 1600;
    let (cursor, ids) = super::changes(&app, &mut w, 1615).await.unwrap();
    assert_eq!(cursor, "1615");
    assert_eq!(ids.len(), 2);
}

#[tokio::test]
async fn codex_gmail_cannot_return_a_different_message_or_enable_push() {
    let (app, bot, watch, _log) = fixture("wrong-id").await;
    let mut input = serde_json::from_value::<crate::mail_watch::Watch>(watch.clone())
        .unwrap()
        .input;
    input.mode = "push".into();
    assert!(
        save_watch(&app, input)
            .await
            .unwrap_err()
            .to_string()
            .contains("fast checks")
    );
    let checked = poll(&app, &bot, &watch).await;
    assert_eq!(checked["status"], "fast");
    queue_pending(&app.db).unwrap();
    let run = app.db.claim_bot(&bot.id).unwrap().unwrap();
    assert!(
        read_message(&app, &run, "def456")
            .await
            .unwrap_err()
            .to_string()
            .contains("assigned message")
    );
}

#[tokio::test]
async fn codex_gmail_requires_matching_read_only_tools_and_an_unambiguous_link() {
    let (app, bot, _, _log) = fixture("normal").await;
    let inventory = connector_policy::inventory(&app, &bot).unwrap();
    let row = &inventory["provider_connections"][0];
    let mut narrowed = row.clone();
    let t = &mut narrowed["tool_schemas"][0];
    let selector = json!({"type":"string","enum":["link-work"]});
    t["runtime_binding"]["link_selector"] = selector.clone();
    t["inputSchema"]["properties"]["link_id"] = selector;
    let choices = super::links(&narrowed).unwrap();
    assert_eq!(choices.len(), 1);
    assert_eq!(choices[0].profile_email, "work@example.test");
    assert_ne!(
        choices[0].id("", "a", "app-mail"),
        choices[0].id("slot2", "a", "app-mail")
    );
    let mut duplicate = row.clone();
    let t = &mut duplicate["tool_schemas"][1];
    let link = json!({"link_id":"link-work","profile_email":"other@example.test"});
    let selector = json!({"type":"string","description":json!([link,link]).to_string()});
    t["runtime_binding"]["link_selector"] = selector.clone();
    t["inputSchema"]["properties"]["link_id"] = selector;
    assert!(super::links(&duplicate).is_none());
    for key in ["read_only", "runtime_binding"] {
        let mut changed = row.clone();
        changed["tool_schemas"][0][key] = Value::Null;
        assert!(super::links(&changed).is_none());
    }
    let mut policy = row.clone();
    policy["provider_requires_review"] = json!(true);
    assert!(super::links(&policy).is_none());
    let public = monitor_accounts(&app, None).unwrap();
    assert!(public.iter().all(|m| m["bot_ids"] == json!([bot.id])));
    let text = json!(public).to_string();
    assert!(!text.contains("link-work") && !text.contains("profile-work"));
}

#[tokio::test]
async fn maintenance_excludes_codex_gmail_calls_and_closes_idle_transports() {
    let (app, _, _, _log) = fixture("normal").await;
    let held = app.codex_mail.lock().await;
    assert_eq!(held.len(), 1);
    assert!(crate::vm_maintenance::leases(&app).is_err());
    drop(held);
    let maintenance = crate::vm_maintenance::leases(&app).unwrap();
    assert!(app.codex_mail.try_lock().is_err());
    drop(maintenance);
    assert!(app.codex_mail.lock().await.is_empty());
}

#[test]
fn codex_gmail_parses_text_only_results_and_rejects_failures() {
    let mut reply = json!({"content":[{"type":"text","text":"{\"message_ids\":[]}"}]});
    assert_eq!(
        super::payload(reply.clone()).unwrap(),
        json!({"message_ids":[]})
    );
    reply["content"][0]["text"] = json!("unstructured");
    assert!(super::payload(reply.clone()).is_err());
    reply["structuredContent"] = json!({"message_ids":[]});
    reply["isError"] = json!(true);
    assert!(super::payload(reply).is_err());
}

#[tokio::test]
async fn codex_overlapping_searches_count_only_new_mail_and_a_full_queue_can_drain() {
    let (app, bot, watch, _log) = fixture("backlog").await;
    let id = watch["id"].as_str().unwrap();
    // Leave room for exactly one new receipt. The search finds one old ID
    // and one new ID, then repeats both on every subsequent poll.
    {
        let c = app.db.0.lock().unwrap();
        c.execute("WITH RECURSIVE batch(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM batch WHERE n<9998)
            INSERT INTO mail_receipts SELECT ?,'msg'||n,json_object('message_id','msg'||n),1,NULL FROM batch",[id]).unwrap();
        c.execute(
            "INSERT INTO mail_receipts VALUES(?,'abc123','{}',1,NULL)",
            [id],
        )
        .unwrap();
    }
    assert_eq!(poll(&app, &bot, &watch).await["status"], "fast");
    let full = poll(&app, &bot, &watch).await;
    assert_eq!(full["status"], "fast");
    let pending = || {
        app.db
            .0
            .lock()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM mail_receipts WHERE watch_id=? AND run_id IS NULL",
                [id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
    };
    assert_eq!(pending(), 10000);
    app.db
        .0
        .lock()
        .unwrap()
        .execute(
            "UPDATE mail_receipts SET message_id='other' WHERE watch_id=? AND message_id='def456'",
            [id],
        )
        .unwrap();
    let failed = poll(&app, &bot, &watch).await;
    assert_eq!(failed["status"], "error");
    assert_eq!(failed["history_id"], full["history_id"]);
    assert_eq!(pending(), 10000);
    queue_pending(&app.db).unwrap();
    assert_eq!(pending(), 9975);
    assert_eq!(poll(&app, &bot, &watch).await["status"], "fast");
    assert_eq!(pending(), 9976);
}

#[tokio::test]
async fn codex_mail_recovery_reads_only_the_original_assignment_and_stops_on_pause() {
    let (app, bot, watch, _log) = fixture("recovery").await;
    poll(&app, &bot, &watch).await;
    queue_pending(&app.db).unwrap();
    let run = app.db.claim_bot(&bot.id).unwrap().unwrap();
    app.db
        .finish(&run.id, "failed", "", "temporary outage")
        .unwrap();
    let next = app.db.continue_task(&run.id).unwrap();
    let retry = app.db.claim_bot(&bot.id).unwrap().unwrap();
    assert_eq!(retry.id, next);
    assert!(read_message(&app, &run, "def456").await.is_err());
    assert!(read_message(&app, &retry, "unknown").await.is_err());
    assert_eq!(
        read_message(&app, &retry, "def456").await.unwrap()["failed"],
        false
    );
    app.db.finish(&next, "failed", "", "interrupted").unwrap();
    let queued = app.db.continue_task(&next).unwrap();
    control(&app, Some(&bot.id), watch["id"].as_str().unwrap(), "pause")
        .await
        .unwrap();
    assert_eq!(app.db.run(&queued).unwrap().status, "cancelled");
}
