use super::*;
use std::sync::Arc;

/// Exercise the provider protocol, common tool dispatcher, SQLite commit,
/// Activity receipt and fresh conversation context together, without a model.
#[tokio::test]
async fn codex_memory_receipts_match_disk_state_after_restart() {
    for failure in ["none", "storage", "oversized"] {
        let directory = std::env::temp_dir().join(format!("kindred-memory-{}", crate::db::id()));
        let path = directory.join("kindred.db").to_string_lossy().into_owned();
        let mut app = crate::tests::app();
        Arc::get_mut(&mut app).unwrap().db = crate::db::Db::open(&path).unwrap();
        let bot = crate::tests::bot(&app.db, "codex");
        let teammate = crate::tests::bot(&app.db, "codex");
        app.db
            .save_bot_text(&bot.id, "memory", "Existing preference.", None)
            .unwrap();
        app.db
            .save_bot_text(&teammate.id, "memory", "Teammate private memory.", None)
            .unwrap();
        if failure == "storage" {
            app.db.0.lock().unwrap().execute_batch(
                "CREATE TEMP TRIGGER reject_memory BEFORE INSERT ON memory_notes BEGIN SELECT RAISE(ABORT,'fixture storage failure'); END;"
            ).unwrap();
        }
        let saved_payload = format!("Existing preference. My ongoing responsibility is inbox management. {}", "Retained context. ".repeat(2000));
        let saved = saved_payload.as_str();
        let script = r#"
import sys,json
failure,saved=sys.argv[1:]
def send(v): print(json.dumps(v),flush=True)
for line in sys.stdin:
    v=json.loads(line);m=v.get('method')
    if m=='initialize': send({'id':v['id'],'result':{}})
    elif m=='initialized': pass
    elif m=='account/read': send({'id':v['id'],'result':{'account':{'type':'chatgpt'}}})
    elif m=='model/list': send({'id':v['id'],'result':{'data':[{'model':'test/model','isDefault':True,'defaultReasoningEffort':'medium','supportedReasoningEfforts':[{'reasoningEffort':'medium'}]}],'nextCursor':None}})
    elif m=='config/read': send({'id':v['id'],'result':{'config':{}}})
    elif m=='app/installed': send({'id':v['id'],'result':{'apps':[]}})
    elif m=='mcpServerStatus/list': send({'id':v['id'],'result':{'data':[],'nextCursor':None}})
    elif m=='thread/start':
        assert any(t['name']=='remember' for t in v['params']['dynamicTools'])
        send({'id':v['id'],'result':{'thread':{'id':'memory-contract'}}})
    elif m=='turn/start':
        send({'id':v['id'],'result':{}})
        send({'id':'save-memory','method':'item/tool/call','params':{'tool':'remember','arguments':{'text':'x'*64001 if failure=='oversized' else saved}}})
    elif v.get('id')=='save-memory':
        assert v['result']['success']==(failure=='none'),v
        receipt=v['result']['contentItems'][0]['text']
        assert ('Memory saved' in receipt)==(failure=='none'),v
        send({'method':'item/completed','params':{'item':{'type':'agentMessage','text':'Saved.' if failure=='none' else 'Save failed.'}}})
        send({'method':'turn/completed','params':{'turn':{'status':'completed'}}})
        break
    else: raise AssertionError('Unexpected frame')
"#;
        let mut command = tokio::process::Command::new("python3");
        command.args(["-u", "-c", script, failure, saved]);
        let mut rpc = Rpc::spawn(command).await.unwrap();
        app.db
            .queue(&bot.id, "Remember your ongoing role", 0)
            .unwrap();
        let run = app.db.claim_bot(&bot.id).unwrap().unwrap();
        let output = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            codex_rpc(&app, &bot, &run, &mut rpc),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(
            output,
            if failure == "none" {
                "Saved."
            } else {
                "Save failed."
            }
        );
        app.db.finish(&run.id, "completed", &output, "").unwrap();
        drop(rpc);
        drop(app);

        let mut reopened = crate::tests::app();
        Arc::get_mut(&mut reopened).unwrap().db = crate::db::Db::open(&path).unwrap();
        let current = reopened.db.bot(&bot.id).unwrap();
        let remembered = crate::memory_notes::text(&reopened.db, &bot.id);
        let expected = if failure == "none" {
            format!("Existing preference. {saved}")
        } else {
            "Existing preference.".into()
        };
        // Identical repeated chunks are kept once; every distinct word survives.
        let words = |t: &str| t.split_whitespace().map(str::to_owned).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(words(&remembered), words(&expected));
        assert_eq!(remembered.contains("My ongoing responsibility is inbox management"), failure == "none");
        assert_eq!(crate::memory_notes::text(&reopened.db, &teammate.id), "Teammate private memory.");
        let events = reopened.db.events(&run.id).unwrap();
        let requests: Vec<_> = events
            .iter()
            .filter(|e| e["kind"] == "tool_requested" && e["body"]["tool"] == "remember")
            .collect();
        let receipts: Vec<_> = events
            .iter()
            .filter(|e| e["kind"] == "tool_result" && e["body"]["tool"] == "remember")
            .collect();
        assert_eq!(requests.len(), 1);
        assert_eq!(receipts.len(), 1);
        assert_eq!(
            requests[0]["body"]["call_id"],
            receipts[0]["body"]["call_id"]
        );
        assert_eq!(receipts[0]["body"]["failed"], failure != "none");
        let next = reopened
            .db
            .queue(&bot.id, "What is your responsibility?", 0)
            .unwrap();
        let context =
            runtime::instructions(&reopened, &current, &reopened.db.run(&next).unwrap()).unwrap();
        assert!(context.contains("Existing preference."));
        assert_eq!(context.contains("My ongoing responsibility is inbox management"), failure == "none");
        assert!(!context.contains("Teammate private memory."));
        drop(reopened);
        std::fs::remove_dir_all(directory).unwrap();
    }
}


#[tokio::test]
async fn a_full_memory_is_summarized_in_batches_without_chat_and_stays_within_budget() {
    let app = crate::tests::app();
    let bot = crate::tests::bot(&app.db, "codex");
    let old: String = (0..280).map(|i| format!("Engagement {i}: {}\n", "completed scan mechanics and receipts ".repeat(5))).collect();
    app.db.save_bot_text(&bot.id, "memory", &format!("# Rules\n- Draft emails, never send without review.\n{old}"), None).unwrap();
    let id = app.db.queue(&bot.id, "Remember the new response preference", 0).unwrap();
    let run = app.db.run(&id).unwrap();
    let saved = runtime::call_tool(&app, &bot, &run, "remember", serde_json::json!({"mode":"append","text":"New standing preference: concise morning reports."})).await.unwrap();
    assert_ne!(saved["failed"], true, "{saved}");
    let before_messages = app.db.0.lock().unwrap().query_row("SELECT count(*) FROM chat_messages", [], |r|r.get::<_,i64>(0)).unwrap();
    let mut rounds = 0;
    loop {
        let notes = crate::memory_notes::context(&app.db, &run, crate::memory_notes::VIEW_TOKENS).unwrap();
        let shown: usize = crate::continuity::store::estimated_tokens(&notes["items"].to_string()) + crate::continuity::store::estimated_tokens(&notes["compress"].to_string());
        assert!(shown <= crate::memory_notes::VIEW_TOKENS + 400, "{shown}");
        let Some(batch) = notes["compress"]["summaries"].as_array() else { break };
        let summaries: Vec<_> = batch.iter().map(|i| serde_json::json!({"node":i["node"],"text":"Earlier engagements: completed scans, receipts archived."})).collect();
        let result = runtime::call_tool(&app, &bot, &run, "memory_compact", serde_json::json!({"summaries":summaries})).await.unwrap();
        assert_ne!(result["failed"], true, "{result}");
        rounds += 1;
        assert!(rounds < 80);
    }
    assert!(rounds > 0);
    let view = crate::memory_maintenance::read(&app.db, &run, &serde_json::json!({})).unwrap().to_string();
    assert!(view.contains("concise morning reports"));
    // Nothing is lost: the oldest rule is still found word for word.
    assert!(crate::memory_maintenance::search(&app.db, &run, &serde_json::json!({"query":"never send without review"})).unwrap()["notes"]["items"][0].as_str().unwrap().contains("Rules: Draft emails"));
    let after_messages = app.db.0.lock().unwrap().query_row("SELECT count(*) FROM chat_messages", [], |r|r.get::<_,i64>(0)).unwrap();
    assert_eq!(before_messages, after_messages, "Memory maintenance adds no chat bubbles");
}


#[test]
fn a_small_context_model_gets_a_bounded_memory_view() {
    let app = crate::tests::app();
    let bot = crate::tests::bot(&app.db, "codex");
    let core: String = (0..250).map(|i| format!("Fact {i}: {}\n", "detail ".repeat(30))).collect();
    app.db.save_bot_text(&bot.id,"memory",&core,None).unwrap();
    let id=app.db.queue(&bot.id,"Remember the new rule",0).unwrap();
    let run=app.db.run(&id).unwrap();
    crate::memory_maintenance::remember(&app.db,&run,&serde_json::json!({"mode":"append","text":"New rule."})).unwrap();
    let bot=app.db.bot(&bot.id).unwrap();
    let tools=crate::tool_catalog::advertised(&app,&bot,&run);
    let instructions=crate::instructions::build(&app,&bot,&run,&tools,Some(32000)).unwrap();
    assert!(instructions.contains("memory_notes"));
    assert!(instructions.contains("New rule."));
    assert!(crate::continuity::store::estimated_tokens(&instructions)
        +crate::continuity::store::estimated_tokens(&serde_json::json!(tools).to_string())
        +crate::continuity::store::estimated_tokens(&run.prompt)<=27200);
}
