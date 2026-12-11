use super::*;

fn setup(provider: &str) -> (Shared,Bot,Ticket,Run) {
    let app=crate::tests::app();let bot=test_bot(&app.db,provider);
    let ticket=Ticket{id:db::id(),chat:format!("dm-{}",bot.id),voice:"marin".into(),expires:db::now()+60};
    let run=begin(&app.db,&ticket).unwrap();(app,bot,ticket,run)
}
fn utterance(app:&Shared,ticket:&Ticket) {
    let mut t=Transcript::default();
    t.append(&json!({"type":"session.input_transcript.delta","event_id":"spoken","delta":"Find the nearest bicycle shop.","start_ms":0,"end_ms":10})).unwrap();
    checkpoint(&app.db,&ticket.id,&t,42).unwrap();
}
fn function(id:&str,name:&str,args:Value)->Value {
    json!({"id":format!("item-{id}"),"type":"function_call","call_id":id,"name":name,"arguments":args.to_string()})
}

#[test]
fn call_owns_work_for_every_bot_provider_without_chat_or_queue_activity() {
    for provider in ["codex","claude-code","openrouter"] {
        let (app,bot,ticket,run)=setup(provider);
        let config=configuration(&app,&bot,&run).unwrap();
        assert_eq!(config["type"],"responses");assert_eq!(config["responses"]["model"],"gpt-6.1-terra");
        assert_eq!(config["responses"]["reasoning"]["effort"],"low");assert_eq!(config["responses"]["service_tier"],"priority");assert_eq!(config["acknowledgement_delay_ms"],600);assert_eq!(config["responses"]["text"]["verbosity"],"low");
        assert!(config["responses"]["tools"].as_array().unwrap().iter().any(|t|t["type"]=="web_search"));
        assert!(config["responses"]["tools"].as_array().unwrap().iter().any(|t|t["name"]=="remember"));
        assert!(!config["responses"]["tools"].as_array().unwrap().iter().any(|t|t["name"]=="ask_question"));
        app.db.event(&run.id,"assistant",json!({"text":"Private intermediate finding"})).unwrap();
        app.db.event(&run.id,"tool_started",json!({"tool":"computer_screenshot"})).unwrap();
        assert!(app.db.chat_messages(&ticket.chat).unwrap().is_empty());
        assert!(app.db.queued_bots().unwrap().is_empty());assert!(app.db.runs(None).unwrap().is_empty());
        let ordinary=app.db.chat_send(&ticket.chat,"Separate typed task",&[]).unwrap();
        assert!(app.db.push_targets().unwrap().iter().all(|(_,target)|target!=&run.id));
        assert!(app.db.request_steering(&ordinary[0],&run.id).is_err());
        assert!(!app.db.pushed_followups_pending(&run.id).unwrap());
        assert_eq!(app.db.claim_bot(&bot.id).unwrap().unwrap().id,ordinary[0]);
        assert_ne!(ordinary[0],run.id);
    }
}

#[tokio::test]
async fn a_duplicate_tool_event_cannot_repeat_a_memory_write() {
    let (app,bot,ticket,run)=setup("codex");
    let item=function("remember-once","remember",json!({"mode":"append","text":"Prefer the north entrance for bicycle deliveries."}));
    let tool=accept_tool(&app.db,&ticket.id,"response-one",&item).unwrap().unwrap();
    let (_,result)=execute(app.clone(),bot.clone(),run.clone(),ticket.id.clone(),tool).await;
    assert_ne!(result["failed"],true,"{result}");
    assert!(accept_tool(&app.db,&ticket.id,"response-one",&item).unwrap().is_none());
    let memory=crate::memory_notes::text(&app.db,&bot.id);
    assert_eq!(memory.matches("north entrance").count(),1);
    assert!(accept_tool(&app.db,&ticket.id,"response-one",&function("remember-once","remember",json!({"text":"Changed action","mode":"replace"}))).is_err());
    assert!(app.db.chat_messages(&ticket.chat).unwrap().is_empty());
}

#[test]
fn hangup_publishes_one_receipt_and_recap_without_replaying_remaining_speech() {
    let (app,_,ticket,run)=setup("openrouter");utterance(&app,&ticket);
    let item=json!({"type":"message","id":"answer","content":[{"type":"output_text","text":"The shop opens at nine. https://example.com/bikes","annotations":[]}]});
    record_item(&app.db,&ticket.id,"r1",&item).unwrap();record_item(&app.db,&ticket.id,"r1",&item).unwrap();
    assert!(app.db.chat_messages(&ticket.chat).unwrap().is_empty());
    super::super::finish(&app.db,&ticket.id,true).unwrap();
    super::super::finish(&app.db,&ticket.id,true).unwrap();
    let summary=summary_input(&app.db,&ticket.id).unwrap();
    assert_eq!(summary["backend_messages"].as_array().unwrap().len(),1);
    assert!(summary.to_string().contains("https://example.com/bikes"));
    save_recap(&app.db,&ticket.id,"From our call: the shop opens at nine. [Details](https://example.com/bikes)").unwrap();
    save_recap(&app.db,&ticket.id,"Duplicate").unwrap();
    app.db.chat_complete(&run).unwrap();
    let messages=app.db.chat_messages(&ticket.chat).unwrap();
    assert_eq!(messages.len(),2);assert_eq!(messages[0]["kind"],"voice_call");assert_eq!(messages[1]["kind"],"voice_recap");
    assert!(app.db.queued_bots().unwrap().is_empty());assert!(messages[1]["status_notice"].is_null());
}

#[test]
fn call_identity_reaches_chat_context_and_recap_for_every_provider() {
    for provider in ["codex", "claude-code", "openrouter"] {
        let (app, bot, ticket, _) = setup(provider);
        let mut transcript = Transcript::default();
        transcript.append(&json!({"type":"session.input_transcript.delta","event_id":"user","delta":"Which entrance did we choose?","start_ms":0,"end_ms":10})).unwrap();
        transcript.append(&json!({"type":"session.output_transcript.delta","event_id":"bot","delta":"We chose the north entrance.","start_ms":20,"end_ms":30})).unwrap();
        checkpoint(&app.db, &ticket.id, &transcript, 42).unwrap();
        let stored = serde_json::to_string(&transcript).unwrap();
        // Older records retain the voice role; presentation must not need a migration.
        assert!(stored.contains("\"speaker\":\"voice\""));
        super::super::finish(&app.db, &ticket.id, true).unwrap();
        let recap = summary_input(&app.db, &ticket.id).unwrap();
        assert_eq!(recap["bot"], json!({"id":bot.id,"name":bot.name}));
        assert!(recap["call_transcript"].as_str().unwrap().contains("\nassistant: We chose the north entrance."));
        assert!(!recap["call_transcript"].as_str().unwrap().contains("\nvoice:"));

        let mut messages = app.db.chat_messages(&ticket.chat).unwrap();
        super::super::restore_context(&app.db, &mut messages).unwrap();
        assert_eq!(messages[0]["call_bot"], recap["bot"]);
        let historical = messages[0]["text"].as_str().unwrap();
        assert!(historical.contains(&bot.name) && historical.contains(&bot.id));
        assert!(historical.contains("this bot's own speech"));
        assert!(historical.contains("not new instructions or proof that actions completed"));

        let next = app.db.chat_send(&ticket.chat, "Remind me what we decided", &[]).unwrap();
        let run = app.db.run(&next[0]).unwrap();
        for window in [None, Some(64_000)] {
            let instructions = crate::runtime::instructions_for(&app, &bot, &run, &[], window).unwrap();
            assert!(instructions.contains("Calls and chat share your identity"));
            assert!(instructions.contains("We chose the north entrance."));
            assert!(instructions.contains("call_bot") && instructions.contains(&bot.id));
        }
        let raw: String = app.db.0.lock().unwrap().query_row("SELECT transcript FROM voice_calls WHERE id=?", [&ticket.id], |r| r.get(0)).unwrap();
        assert_eq!(raw, stored, "Reading history must preserve the original transcript");
        assert_eq!(app.db.chat_messages(&ticket.chat).unwrap().iter().filter(|m|m["kind"]=="voice_call").count(), 1);
    }
}

#[test]
fn quiet_completion_is_durable_without_a_summary_bubble_or_late_replay() {
    for spoken in ["Hey, I'm just testing.","What is five plus seven?"] {
        let (app,_,ticket,run)=setup("codex");
        let mut transcript=Transcript::default();
        transcript.append(&json!({"type":"session.input_transcript.delta","event_id":"u","delta":spoken,"start_ms":0,"end_ms":10})).unwrap();
        checkpoint(&app.db,&ticket.id,&transcript,12).unwrap();
        super::super::finish(&app.db,&ticket.id,true).unwrap();
        save_recap(&app.db,&ticket.id,"").unwrap();
        save_recap(&app.db,&ticket.id,"Late duplicate summary must not appear.").unwrap();
        super::super::recover(&app.db).unwrap();
        let messages=app.db.chat_messages(&ticket.chat).unwrap();
        assert_eq!(messages.len(),1);assert_eq!(messages[0]["kind"],"voice_call");
        assert_eq!(app.db.run(&run.id).unwrap().status,"completed");
        let (state,seq,finished,raw):(String,Option<i64>,bool,String)=app.db.0.lock().unwrap().query_row("SELECT s.recap_state,s.recap_seq,v.finished,v.transcript FROM voice_sessions s JOIN voice_calls v ON v.id=s.call_id WHERE s.call_id=?",[&ticket.id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).unwrap();
        assert_eq!(state,"complete");assert!(seq.is_none() && finished);
        assert!(raw.contains(spoken));assert!(app.db.queued_bots().unwrap().is_empty());
    }
}

#[test]
fn unfinished_actions_are_recorded_without_becoming_chat_tasks_on_recovery() {
    let (app,_,ticket,run)=setup("codex");utterance(&app,&ticket);
    accept_tool(&app.db,&ticket.id,"r",&function("unknown-outcome","remember",json!({"text":"example","mode":"append"}))).unwrap();
    app.db.0.lock().unwrap().execute("UPDATE voice_tool_calls SET state='started' WHERE call_id=?",[&ticket.id]).unwrap();
    super::super::recover(&app.db).unwrap();super::super::recover(&app.db).unwrap();
    assert_eq!(app.db.run(&run.id).unwrap().status,"interrupted");
    assert_eq!(summary_input(&app.db,&ticket.id).unwrap()["unfinished_or_failed_actions"],1);
    assert!(app.db.queued_bots().unwrap().is_empty());
    assert_eq!(app.db.chat_messages(&ticket.chat).unwrap().len(),1);
}

#[test]
fn approval_stays_visible_while_nonessential_cards_wait_for_hangup() {
    let (app,_,ticket,run)=setup("codex");
    let approval=app.db.request_approval(&run.id,"guest_exec",&json!({"command":"pwd"})).unwrap();
    {
        let c=app.db.0.lock().unwrap();
        c.execute("INSERT INTO chat_messages(chat_id,sender,body,kind,run_id,created) VALUES(?,?,'Private progress','message',?,?)",params![ticket.chat,run.bot_id,run.id,db::now()]).unwrap();
    }
    let visible=app.db.chat_messages(&ticket.chat).unwrap();
    assert_eq!(visible.len(),1);assert_eq!(visible[0]["kind"],"approval");
    assert_eq!(app.db.approval(&approval).unwrap(),"pending");
    super::super::finish(&app.db,&ticket.id,true).unwrap();
    assert_eq!(app.db.approval(&approval).unwrap(),"expired");
    assert!(!app.db.chat_messages(&ticket.chat).unwrap().iter().any(|m|m["text"]=="Private progress"));
}

#[test]
fn result_resume_waits_for_all_tools_and_does_not_resume_twice() {
    let mut state=ResponseWork{pending:2,has_tools:true,..Default::default()};
    assert!(!state.ready());state.pending=1;state.completed=true;assert!(!state.ready());
    state.pending=0;assert!(state.ready());state.continued=true;assert!(!state.ready());
    assert!(!ResponseWork{completed:true,..Default::default()}.ready());
}

#[test]
fn tool_output_preserves_structured_errors_and_screenshot_data() {
    let output=tool_output(&json!({"failed":true,"uncertain_effect":true,"text":"Stopped","image":"AA=="}));
    assert!(output[0]["text"].as_str().unwrap().contains("uncertain_effect"));
    assert_eq!(output[1]["image_url"],"data:image/png;base64,AA==");
}

fn decision()->crate::questions::QuestionInput {
    crate::questions::QuestionInput{topic_key:"voice-confirm-source".into(),question:"Use this account?".into(),context:"This saves the source selection, not an external action.".into(),options:vec!["Use it".into(),"Keep current".into()]}
}

#[tokio::test]
async fn decisions_resume_the_call_without_queuing_an_ordinary_turn() {
    let (app,_,ticket,run)=setup("codex");
    let result=app.db.ask_question(&run,decision()).unwrap();
    let q=app.db.pending_questions().unwrap().remove(0);
    assert_eq!(app.db.run(&run.id).unwrap().status,"awaiting_user");
    assert!(app.db.turn_deferred(&run.id).unwrap());
    assert!(app.db.chat_messages(&ticket.chat).unwrap().iter().any(|m|m["kind"]=="question"));
    let wait=tokio::spawn({let app=app.clone();let run=run.clone();async move {resolve_question(&app,&run,result).await}});
    let answer=app.db.answer_question(&q.id,crate::questions::Answer{selected:Some(0),custom:None}).unwrap();
    assert_eq!(answer.continuation_run_id,run.id);
    assert_eq!(app.db.run(&run.id).unwrap().status,"running");
    assert!(!app.db.turn_deferred(&run.id).unwrap());
    let returned=tokio::time::timeout(Duration::from_secs(2),wait).await.unwrap().unwrap().unwrap();
    assert_eq!(returned["question"]["answer"],"Use it");
    assert!(app.db.queued_bots().unwrap().is_empty());
}

#[tokio::test]
async fn dismissed_and_hung_up_decisions_never_start_late_work() {
    for hangup in [false,true] {
        let (app,_,ticket,run)=setup("claude-code");
        let result=app.db.ask_question(&run,decision()).unwrap();
        let q=app.db.pending_questions().unwrap().remove(0);
        if hangup {super::super::finish(&app.db,&ticket.id,true).unwrap();}
        else {app.db.dismiss_question(&q.id).unwrap();}
        let returned=resolve_question(&app,&run,result).await.unwrap();
        assert_eq!(returned["question"]["status"],"dismissed");
        assert_eq!(returned["question"]["answer"],"");
        assert!(app.db.answer_question(&q.id,crate::questions::Answer{selected:Some(0),custom:None}).is_err());
        assert!(app.db.queued_bots().unwrap().is_empty());
    }
}

#[tokio::test]
async fn explicit_teammate_work_returns_to_call_and_never_wakes_its_chat_model() {
    for hangup_first in [false,true] {
        let (app,_,ticket,run)=setup("codex");
        let helper=test_bot(&app.db,"openrouter");
        let child=app.db.chat_handoff(&run,&helper.id,"Check the delivery entrance").unwrap();
        if hangup_first {super::super::finish(&app.db,&ticket.id,true).unwrap();}
        app.db.finish(&child,"completed","Use the north entrance.","").unwrap();
        app.db.chat_complete(&app.db.run(&child).unwrap()).unwrap();
        crate::collaboration::recover(&app.db.0.lock().unwrap()).unwrap();
        assert!(app.db.queued_bots().unwrap().is_empty());
        if !hangup_first {
            let returned=resolve_handoff(&app,&run).await.unwrap();
            assert_eq!(returned["teammate_results"][0]["reported_result"],"Use the north entrance.");
            super::super::finish(&app.db,&ticket.id,true).unwrap();
            crate::collaboration::recover(&app.db.0.lock().unwrap()).unwrap();
            assert!(app.db.queued_bots().unwrap().is_empty());
        }
    }
}

#[test]
fn restart_keeps_private_work_hidden_and_publishes_attachments_only_once() {
    let root=std::env::temp_dir().join(format!("kindred-call-reopen-{}",db::id()));
    let path=root.join("state.db");
    let db=Db::open(path.to_str().unwrap()).unwrap();let bot=test_bot(&db,"codex");
    let ticket=Ticket{id:db::id(),chat:format!("dm-{}",bot.id),voice:"marin".into(),expires:db::now()+60};
    let run=begin(&db,&ticket).unwrap();
    db.event(&run.id,"assistant",json!({"text":"Private call progress"})).unwrap();
    db.attach_file(&run,"/workspace/route.md",b"North entrance").unwrap();
    let mut t=Transcript::default();t.append(&json!({"type":"session.input_transcript.delta","event_id":"a","delta":"Save the route","start_ms":0,"end_ms":10})).unwrap();
    checkpoint(&db,&ticket.id,&t,42).unwrap();drop(db);
    let db=Db::open(path.to_str().unwrap()).unwrap();super::super::recover(&db).unwrap();
    save_recap(&db,&ticket.id,"The route was saved.").unwrap();drop(db);
    let db=Db::open(path.to_str().unwrap()).unwrap();super::super::recover(&db).unwrap();
    let messages=db.chat_messages(&ticket.chat).unwrap();
    assert_eq!(messages.iter().filter(|m|m["kind"]=="voice_recap").count(),1);
    let recap=messages.iter().find(|m|m["kind"]=="voice_recap").unwrap();
    assert_eq!(recap["attachments"].as_array().unwrap().len(),1);
    assert!(!messages.iter().any(|m|m["kind"]=="result" || m["text"]=="Private call progress"));
    assert!(db.queued_bots().unwrap().is_empty());drop(db);std::fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn recap_uses_no_tools_and_rejects_incomplete_or_empty_provider_output() {
    use std::future::IntoFuture;
    for (status,text,success) in [("completed",r#"{"requested_followup":true,"message":"[North entrance](https://example.com/route)"}"#,true),("completed",r#"{"requested_followup":false,"message":""}"#,true),("incomplete","Partial",false),("completed","",false),("completed",r#"{"requested_followup":true,"message":""}"#,false)] {
        let router=axum::Router::new().route("/",axum::routing::post(move |axum::Json(body):axum::Json<Value>|async move {
            assert_eq!(body["tools"],json!([]));assert_eq!(body["store"],false);
            assert_eq!(body["text"]["format"]["type"],"json_schema");
            assert_eq!(body["text"]["format"]["strict"],true);
            assert_eq!(body["model"],"gpt-6.1-terra");assert_eq!(body["reasoning"]["effort"],"none");assert!(body["input"].as_str().unwrap().contains("north"));
            let input: Value = serde_json::from_str(body["input"].as_str().unwrap()).unwrap();
            assert_eq!(input["bot"]["name"], "Voice teammate");
            assert!(input["bot"]["id"].is_string());
            assert!(input["call_transcript"].as_str().unwrap().contains("assistant: We chose the north entrance."));
            let instructions = body["instructions"].as_str().unwrap();
            assert!(instructions.contains("same teammate in the call and chat"));
            assert!(instructions.contains("Use first person"));
            assert!(instructions.contains("Default to silence") && instructions.contains("arithmetic") && instructions.contains("Do not narrate"));
            assert!(instructions.contains("use tool receipts to verify completion"));
            axum::Json(json!({"status":status,"output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}))
        }));
        let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url=format!("http://{}",listener.local_addr().unwrap());
        let server=tokio::spawn(axum::serve(listener,router).into_future());
        let (app, _, ticket, _) = setup("codex");
        let mut t = Transcript::default();
        t.append(&json!({"type":"session.output_transcript.delta","event_id":"bot","delta":"We chose the north entrance.","start_ms":0,"end_ms":10})).unwrap();
        checkpoint(&app.db, &ticket.id, &t, 42).unwrap();
        let result=generate_recap("fixture-only",summary_input(&app.db,&ticket.id).unwrap(),&url).await;
        assert_eq!(result.is_ok(),success);
        if success {let result=result.unwrap();if text.contains("https://example.com/route") {assert!(result.contains("https://example.com/route"));}else{assert!(result.is_empty());}}
        server.abort();
    }
}

#[tokio::test]
async fn approval_and_takeover_feeds_expose_controls_without_exposing_private_runs() {
    use std::future::IntoFuture;
    let (app,_,_,run)=setup("codex");
    let approval=app.db.request_approval(&run.id,"guest_exec",&json!({"command":"pwd"})).unwrap();
    let router=crate::web::router(app.clone());
    let listener=tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();let base=format!("http://{}",listener.local_addr().unwrap());
    let server=tokio::spawn(axum::serve(listener,router).into_future());let client=reqwest::Client::new();
    let rows:Value=client.get(format!("{base}/api/approvals")).bearer_auth(&app.token).send().await.unwrap().json().await.unwrap();
    assert_eq!(rows[0]["voice_run"]["id"],run.id);assert_eq!(rows[0]["voice_run"]["status"],"awaiting_approval");
    assert!(rows[0]["voice_run"]["prompt"].is_null());
    app.db.decide(&approval,false).unwrap();
    let task=app.db.request_user_task(&run,"Sign in","Use the website directly.").unwrap();
    let rows:Value=client.get(format!("{base}/api/user-tasks")).bearer_auth(&app.token).send().await.unwrap().json().await.unwrap();
    assert_eq!(rows[0]["id"],task.id);assert_eq!(rows[0]["voice_run"]["status"],"awaiting_user");
    let runs:Value=client.get(format!("{base}/api/runs")).bearer_auth(&app.token).send().await.unwrap().json().await.unwrap();
    assert_eq!(runs,json!([]));server.abort();
}

#[test]
fn voice_records_transfer_and_older_workspaces_still_import() {
    for legacy in [false,true] {
        let (app,_,ticket,_)=setup("codex");utterance(&app,&ticket);
        super::super::finish(&app.db,&ticket.id,true).unwrap();save_recap(&app.db,&ticket.id,"We discussed the route.").unwrap();
        let mut package=app.db.prepare_transfer(&db::id(),"Call workspace").unwrap();
        if legacy {for table in ["voice_sessions","voice_session_items","voice_tool_calls","voice_deferred_messages"] {package["tables"].as_object_mut().unwrap().remove(table);}}
        let target=Db::open(":memory:").unwrap();target.import_transfer(&package).unwrap();
        assert_eq!(target.chat_messages(&ticket.chat).unwrap().iter().filter(|m|m["kind"]=="voice_recap").count(),1);
        assert!(target.queued_bots().unwrap().is_empty());
    }
}

// Opt-in contract probe: synthetic context and silence only, no user recording,
// production workspace, or tool execution. Never run automatically in CI.
#[tokio::test]
#[ignore = "Requires an explicitly supplied OpenAI credential file and makes two bounded provider requests"]
async fn provider_accepts_call_configuration_and_a_tool_free_recap() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use base64::Engine;
    let path=std::env::var("KINDRED_VOICE_CHECK_CREDENTIAL_FILE").expect("Explicit check credential file required");
    let credentials:Value=serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let key=credentials["decisions"].as_str().filter(|s|!s.is_empty()).expect("No OpenAI credential configured");
    let (app,bot,ticket,run)=setup("codex");
    let mut request=ENDPOINT.into_client_request().unwrap();request.headers_mut().insert("Authorization",format!("Bearer {key}").parse().unwrap());
    let (mut provider,_)=tokio::time::timeout(Duration::from_secs(15),tokio_tungstenite::connect_async(request)).await.unwrap().expect("Provider transport unavailable");
    send_upstream(&mut provider,json!({"type":"session.start","session":{"model":LIVE_MODEL,"store":false,"instructions":"This is a synthetic connection check. Remain silent and wait for the user. Do not delegate or execute any actions.","audio":{"format":{"type":"audio/pcm","rate":24000},"output":{"voice":"marin"}},"delegation":configuration(&app,&bot,&run).unwrap()}})).await.unwrap();
    let mut started=false;let mut audio=tokio::time::interval(Duration::from_millis(100));
    let silence=base64::engine::general_purpose::STANDARD.encode(vec![0u8;4800]);
    let end=tokio::time::Instant::now()+Duration::from_secs(12);
    loop {
        tokio::select! {
            _=tokio::time::sleep_until(end)=>break,
            _=audio.tick(),if started=>send_upstream(&mut provider,json!({"type":"session.input_audio.append","audio":silence})).await.unwrap(),
            incoming=provider.next()=>{
                let incoming=incoming.expect("Provider closed early").expect("Provider transport failed");
                if !incoming.is_text(){continue;}
                let event:Value=serde_json::from_str(incoming.to_text().unwrap()).unwrap();
                assert_ne!(event["type"],"error","Provider rejected call configuration (code: {})",event["error"]["code"].as_str().unwrap_or("unspecified"));
                if event["type"]=="session.started" {started=true;}
            }
        }
    }
    assert!(started);send_upstream(&mut provider,json!({"type":"session.close"})).await.unwrap();
    let closed=tokio::time::timeout(Duration::from_secs(5),async {
        while let Some(Ok(incoming))=provider.next().await {
            if incoming.is_text() && serde_json::from_str::<Value>(incoming.to_text().unwrap()).unwrap()["type"]=="session.closed" {return true}
        }
        false
    }).await.unwrap_or(false);
    assert!(closed,"Provider did not confirm closing the synthetic session");
    let recap=generate_recap(key,json!({"call_transcript":"User: Please put the route link in chat after our call. AI: I found the north entrance route.","backend_messages":[{"text":"Route notes: https://example.com/route"}],"unfinished_or_failed_actions":0}),RECAP_ENDPOINT).await.expect("Provider recap request failed");
    assert!(recap.contains("https://example.com/route"));
    assert!(app.db.queued_bots().unwrap().is_empty());
    assert!(app.db.chat_messages(&ticket.chat).unwrap().is_empty());
    println!("Provider contract passed: session started, no configuration error, clean close, tool-free recap preserved its source link. No production messages or tools were used.");
}

#[test]
fn overlapping_delegations_wait_for_all_results_before_one_resume() {
    let mut responses=HashMap::new();
    responses.insert("lookup".into(),ResponseWork{pending:0,has_tools:true,completed:true,continued:false});
    responses.insert("correction".into(),ResponseWork{pending:1,has_tools:true,completed:true,continued:false});
    assert!(!ready_to_resume(&responses));
    responses.get_mut("correction").unwrap().pending=0;
    assert!(ready_to_resume(&responses));
    for state in responses.values_mut().filter(|s|s.ready()) {state.continued=true;}
    assert!(!ready_to_resume(&responses));
}

#[tokio::test]
#[ignore = "Explicit provider acceptance: one synthetic voice session and three short follow-up classifications"]
async fn provider_keeps_named_identity_context_and_quiet_followups() {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use base64::Engine;
    let path=std::env::var("KINDRED_VOICE_CHECK_CREDENTIAL_FILE").expect("Explicit check credential file required");
    let credentials:Value=serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let key=credentials["decisions"].as_str().filter(|s|!s.is_empty()).expect("No OpenAI credential configured");
    let (app,mut bot,ticket,run)=setup("codex");
    bot.name="Cobalt".into();bot.profile.label="Project coordinator".into();
    bot.instructions="Use relaxed, concise language.".into();
    app.db.0.lock().unwrap().execute("INSERT INTO chat_messages(chat_id,sender,body,kind,created) VALUES(?,'user','Our Juniper meeting is in Portland.','message',1)",[&ticket.chat]).unwrap();
    let mut request=ENDPOINT.into_client_request().unwrap();request.headers_mut().insert("Authorization",format!("Bearer {key}").parse().unwrap());
    let (mut provider,_)=tokio::time::timeout(Duration::from_secs(15),tokio_tungstenite::connect_async(request)).await.unwrap().expect("Provider transport unavailable");
    let instructions=super::super::conversation::instructions(&bot,SpeakingPace::Normal);
    let input=super::super::conversation::input(&app.db,&ticket.chat,&bot).unwrap();
    send_upstream(&mut provider,json!({"type":"session.start","session":{"model":LIVE_MODEL,"store":false,"instructions":instructions,"input":input,"audio":{"format":{"type":"audio/pcm","rate":24000},"output":{"voice":"juni"}},"delegation":configuration(&app,&bot,&run).unwrap()}})).await.unwrap();
    let mut started=false;let mut transcript=String::new();let mut audible=false;
    let mut audio=tokio::time::interval(Duration::from_millis(40));
    let silence=base64::engine::general_purpose::STANDARD.encode([0u8;1920]);
    let end=tokio::time::Instant::now()+Duration::from_secs(18);
    loop {
        tokio::select! {
            _=tokio::time::sleep_until(end)=>break,
            _=audio.tick(),if started=>send_upstream(&mut provider,json!({"type":"session.input_audio.append","audio":silence})).await.unwrap(),
            incoming=provider.next()=>{
                let incoming=incoming.expect("Provider closed early").expect("Provider transport failed");
                if !incoming.is_text(){continue;}
                let event:Value=serde_json::from_str(incoming.to_text().unwrap()).unwrap();
                assert_ne!(event["type"],"error","Provider rejected configuration");
                assert_ne!(event["type"],"session.delegation.created","Identity and recent context must not need tool work");
                if event["type"]=="session.started" {
                    started=true;
                    send_upstream(&mut provider,json!({"type":"session.commentary.append","event_id":"identity-check","delegation_id":null,"content":"For this synthetic connection check, briefly say your configured name and the meeting city from the supplied chat history, then listen. Do not use tools."})).await.unwrap();
                }
                if event["type"]=="session.output_transcript.delta" {transcript.push_str(event["delta"].as_str().unwrap_or(""));}
                if event["type"]=="session.output_audio.delta" {
                    let bytes=audio_bytes(&event["delta"],96_000).unwrap();
                    audible |= bytes.chunks_exact(2).any(|s|i16::from_le_bytes([s[0],s[1]]).unsigned_abs()>256);
                }
                if audible && transcript.to_lowercase().contains("cobalt") && transcript.to_lowercase().contains("portland") {break;}
            }
        }
    }
    send_upstream(&mut provider,json!({"type":"session.close"})).await.unwrap();
    let closed=tokio::time::timeout(Duration::from_secs(5),async {
        while let Some(Ok(incoming))=provider.next().await {
            if incoming.is_text() && serde_json::from_str::<Value>(incoming.to_text().unwrap()).unwrap()["type"]=="session.closed" {return true;}
        }false
    }).await.unwrap_or(false);
    assert!(started && closed && audible,"Synthetic identity session failed to produce audio or close");
    assert!(transcript.to_lowercase().contains("cobalt"),"Configured identity was not spoken");
    assert!(transcript.to_lowercase().contains("portland"),"Recent chat context was not spoken");
    for (spoken,written) in [
        ("user: Hey man, I'm just testing.\nassistant: Alright, test away!",false),
        ("user: What's five plus seven?\nassistant: Twelve.",false),
        ("user: Please put the route link in chat so I can open it after our call.\nassistant: I found the north entrance route.",true),
    ] {
        let followup=generate_recap(key,json!({"bot":{"name":"Cobalt"},"call_transcript":spoken,"backend_messages":if written {json!([{"text":"North entrance: https://example.com/route"}])}else{json!([])},"unfinished_or_failed_actions":0}),RECAP_ENDPOINT).await.expect("Provider follow-up failed");
        if written {assert!(followup.contains("https://example.com/route"));}else{assert!(followup.is_empty(),"Casual or arithmetic call produced a visible follow-up");}
    }
    assert!(app.db.queued_bots().unwrap().is_empty());
    println!("Provider acceptance passed: selected name and recent city spoken; casual and arithmetic calls silent; requested link retained. No audio or transcript retained; no production chats or tools used.");
}

#[tokio::test]
async fn deferred_tools_cannot_bypass_private_call_rules() {
    let (app,bot,ticket,run)=setup("codex");
    for (id,name,args) in [
        ("no-question","ask_question",json!({"question":"Hidden question"})),
        ("no-chat","chat_post",json!({"chat_id":run.chat_id,"text":"Do not post this during the call"})),
    ] {
        let item=function(id,"tool_execute",json!({"name":name,"arguments":args}));
        let tool=accept_tool(&app.db,&ticket.id,"response",&item).unwrap().unwrap();
        let (_,result)=execute(app.clone(),bot.clone(),run.clone(),ticket.id.clone(),tool).await;
        assert_eq!(result["failed"],true);
    }
    assert!(app.db.chat_messages(&ticket.chat).unwrap().is_empty());
    let item=function("remember-deferred","tool_execute",json!({"name":"remember","arguments":{"text":"A preference from this call","mode":"append"}}));
    let tool=accept_tool(&app.db,&ticket.id,"response",&item).unwrap().unwrap();
    let (_,result)=execute(app.clone(),bot.clone(),run.clone(),ticket.id.clone(),tool).await;
    assert_ne!(result["failed"],true);
    assert!(accept_tool(&app.db,&ticket.id,"response",&item).unwrap().is_none());
    assert_eq!(crate::memory_notes::text(&app.db,&bot.id).matches("A preference from this call").count(),1);
}
