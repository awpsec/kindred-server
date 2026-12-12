use crate::{db, routine_completion as policy, runtime, tests};
use serde_json::json;
fn scheduled(app: &runtime::Shared, bot: &db::Bot) -> String {
    let id = app
        .db
        .queue(&bot.id, "Synthetic scheduled check", 0)
        .unwrap();
    let c = app.db.0.lock().unwrap();
    c.execute(
        "INSERT INTO routine_runs VALUES(?,'synthetic-routine',0)",
        [&id],
    )
    .unwrap();
    policy::register(&c, &id, &id).unwrap();
    id
}
fn outcome(app: &runtime::Shared, id: &str, kind: &str, text: &str) {
    let mut c = app.db.0.lock().unwrap();
    let tx = c.transaction().unwrap();
    policy::complete(&tx, id, &json!({"outcome":kind,"report":text})).unwrap();
    tx.commit().unwrap();
}
fn finish(app: &runtime::Shared, id: &str, status: &str, text: &str, error: &str) {
    app.db.finish(id, status, text, error).unwrap();
    app.db.event(id, "run_finished", json!({})).unwrap();
    app.db.chat_complete(&app.db.run(id).unwrap()).unwrap();
}
fn results(app: &runtime::Shared, id: &str) -> Vec<serde_json::Value> {
    app.db
        .chat_messages(&app.db.run(id).unwrap().chat_id)
        .unwrap()
        .into_iter()
        .filter(|v| v["run_id"] == id && v["kind"] == "result")
        .collect()
}
#[test]
fn structured_report_replaces_provisional_text_and_delivers_once() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    app.db
        .event(
            &id,
            "assistant",
            json!({"text":"Private check in progress"}),
        )
        .unwrap();
    outcome(&app, &id, "report", "A synthetic game changed.");
    finish(&app, &id, "completed", "Unclassified provider prose", "");
    app.db.chat_complete(&app.db.run(&id).unwrap()).unwrap();
    assert_eq!(app.db.run(&id).unwrap().output, "A synthetic game changed.");
    assert_eq!(results(&app, &id).len(), 1);
    assert_eq!(results(&app, &id)[0]["text"], "A synthetic game changed.");
    assert!(
        !app.db
            .chat_messages(&app.db.run(&id).unwrap().chat_id)
            .unwrap()
            .iter()
            .any(|v| v["text"] == "Private check in progress")
    );
    let c = app.db.0.lock().unwrap();
    let raw: String = c
        .query_row(
            "SELECT body FROM events WHERE run_id=? AND kind='routine_provider_final'",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(raw.contains("Unclassified provider prose"));
}
#[test]
fn omission_is_an_actionable_failure_but_provider_failure_is_preserved() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    finish(&app, &id, "completed", "", "");
    let run = app.db.run(&id).unwrap();
    assert_eq!(run.status, "failed");
    assert!(run.error.contains("did not classify"));
    assert_eq!(results(&app, &id).len(), 1);
    let other = scheduled(&app, &bot);
    finish(
        &app,
        &other,
        "failed",
        "",
        "Specific synthetic provider outage",
    );
    assert_eq!(
        app.db.run(&other).unwrap().error,
        "Specific synthetic provider outage"
    );
}
#[test]
fn quiet_has_no_public_result_or_completion_alert() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    outcome(&app, &id, "quiet", "");
    finish(&app, &id, "completed", "Ignored no-change prose", "");
    assert!(results(&app, &id).is_empty());
    assert_eq!(app.db.run(&id).unwrap().output, "");
    assert!(
        !app.db.notifications(Some(0)).unwrap()["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["run_id"] == id)
    );
}
#[test]
fn outcome_validation_refuses_empty_errors_model_lineage_and_error_hiding() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    {
        let c = app.db.0.lock().unwrap();
        for value in [
            json!({"outcome":"report","report":" "}),
            json!({"outcome":"error"}),
            json!({"outcome":"quiet","report":"hidden"}),
            json!({"outcome":"quiet","root_run_id":id}),
            json!({"outcome":"other"}),
        ] {
            assert!(policy::complete(&c, &id, &value).is_err());
        }
    }
    app.db
        .event(
            &id,
            "tool_result",
            json!({"failed":true,"text":"Action failed"}),
        )
        .unwrap();
    assert!(policy::complete(&app.db.0.lock().unwrap(), &id, &json!({"outcome":"quiet"})).is_err());
    outcome(&app, &id, "error", "Action failed; needs attention.");
    finish(&app, &id, "completed", "", "");
    assert_eq!(
        app.db.run(&id).unwrap().error,
        "Action failed; needs attention."
    );
}
#[test]
fn recovery_fences_old_callbacks_and_keeps_distinct_occurrences() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    finish(&app, &id, "failed", "", "Synthetic outage");
    let next = app.db.continue_task(&id).unwrap();
    assert_eq!(app.db.continue_task(&id).unwrap(), next);
    outcome(&app, &next, "report", "Same report");
    finish(&app, &next, "completed", "", "");
    finish(&app, &id, "completed", "Late obsolete reply", "");
    assert_eq!(app.db.run(&id).unwrap().status, "failed");
    assert_eq!(results(&app, &next).len(), 1);
    let separate = scheduled(&app, &bot);
    outcome(&app, &separate, "report", "Same report");
    finish(&app, &separate, "completed", "", "");
    assert_eq!(results(&app, &separate).len(), 1);
}
#[test]
fn direct_interactive_completion_and_scheduled_yields_remain_unchanged() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let direct = app.db.queue(&bot.id, "Interactive", 0).unwrap();
    finish(&app, &direct, "completed", "Ordinary reply", "");
    assert_eq!(app.db.run(&direct).unwrap().output, "Ordinary reply");
    let id = scheduled(&app, &bot);
    app.db.event(&id, "process_wait", json!({})).unwrap();
    app.db
        .finish(&id, "completed", "Waiting for command", "")
        .unwrap();
    assert_eq!(app.db.run(&id).unwrap().status, "completed");
}
#[test]
fn changed_recovery_membership_refuses_without_creating_a_retry() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    finish(&app, &id, "failed", "", "Synthetic outage");
    let next = app.db.continue_task(&id).unwrap();
    app.db.finish(&next, "failed", "", "Second outage").unwrap();
    app.db
        .0
        .lock()
        .unwrap()
        .execute(
            "UPDATE routine_runs SET routine_id='different' WHERE run_id=?",
            [&next],
        )
        .unwrap();
    assert!(app.db.continue_task(&next).is_err());
    assert!(policy::current(&app.db.0.lock().unwrap(), &next).is_err());
}
#[tokio::test]
async fn actual_tool_uses_server_identity_and_ends_with_a_structured_report() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    let run = app.db.claim_bot(&bot.id).unwrap().unwrap();
    assert_eq!(run.id, id);
    let result = runtime::call_tool(
        &app,
        &bot,
        &run,
        "routine_complete",
        json!({"outcome":"report","report":"Verified synthetic update"}),
    )
    .await
    .unwrap();
    assert_eq!(result["routine_complete"], true);
    finish(&app, &id, "completed", "Extra raw provider final", "");
    assert_eq!(app.db.run(&id).unwrap().output, "Verified synthetic update");
    let direct = app.db.queue(&bot.id, "Interactive", 0).unwrap();
    let run = app.db.run(&direct).unwrap();
    let denied = runtime::call_tool(
        &app,
        &bot,
        &run,
        "routine_complete",
        json!({"outcome":"quiet"}),
    )
    .await
    .unwrap();
    assert_eq!(denied["failed"], true);
}
#[test]
fn explicit_reports_are_not_classified_by_their_words() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    outcome(&app, &id, "report", "<finish_quietly />");
    finish(&app, &id, "completed", "", "");
    assert_eq!(results(&app, &id).len(), 1);
    assert_eq!(app.db.run(&id).unwrap().output, "<finish_quietly />");
}
#[test]
fn quiet_does_not_change_chat_attention_sidebar_or_message_page() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    let chat = app.db.run(&id).unwrap().chat_id;
    let before = app.db.attention().unwrap()["chats"][&chat].clone();
    let messages_before = app.db.chat_messages(&chat).unwrap();
    let last = app.db.chat(&chat).unwrap().last_message;
    app.db
        .event(
            &id,
            "assistant",
            json!({"text":"Private synthetic progress"}),
        )
        .unwrap();
    outcome(&app, &id, "quiet", "");
    finish(&app, &id, "completed", "Private final", "");
    assert_eq!(app.db.attention().unwrap()["chats"][&chat], before);
    assert_eq!(app.db.chat(&chat).unwrap().last_message, last);
    let after = app.db.chat_messages(&chat).unwrap();
    let content = |mut rows: Vec<serde_json::Value>| {
        for row in &mut rows {
            row.as_object_mut().unwrap().remove("delivery");
        }
        rows
    };
    assert_eq!(content(after.clone()), content(messages_before));
    assert_eq!(after[0]["delivery"][0]["status"], "completed");
}
#[test]
fn pending_decisions_remain_visible_and_cannot_be_quietly_completed() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    let run = app.db.claim_bot(&bot.id).unwrap().unwrap();
    assert_eq!(run.id, id);
    app.db
        .ask_question(
            &run,
            crate::questions::QuestionInput {
                topic_key: "synthetic-choice".into(),
                question: "Choose the next action".into(),
                context: "Synthetic context".into(),
                options: vec!["Wait".into(), "Proceed".into()],
            },
        )
        .unwrap();
    assert!(policy::complete(&app.db.0.lock().unwrap(), &id, &json!({"outcome":"quiet"})).is_err());
    app.db.finish(&id, "completed", "", "").unwrap();
    assert_eq!(app.db.run(&id).unwrap().status, "completed");
    assert!(
        app.db
            .chat_messages(&run.chat_id)
            .unwrap()
            .iter()
            .any(|v| v["kind"] == "question")
    );
    let approval = scheduled(&app, &bot);
    let card = app
        .db
        .request_approval(&approval, "synthetic_action", &json!({}))
        .unwrap();
    assert!(
        policy::complete(
            &app.db.0.lock().unwrap(),
            &approval,
            &json!({"outcome":"quiet"})
        )
        .is_err()
    );
    assert_eq!(app.db.approval(&card).unwrap(), "pending");
}
#[test]
fn simultaneous_retry_clicks_have_one_successor_and_one_public_report() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    finish(&app, &id, "failed", "", "Synthetic outage");
    let successors = std::thread::scope(|scope| {
        let a = scope.spawn(|| app.db.continue_task(&id).unwrap());
        let b = scope.spawn(|| app.db.continue_task(&id).unwrap());
        (a.join().unwrap(), b.join().unwrap())
    });
    assert_eq!(successors.0, successors.1);
    outcome(&app, &successors.0, "report", "Verified finding");
    finish(&app, &successors.0, "completed", "", "");
    finish(&app, &successors.0, "failed", "", "Late duplicate callback");
    assert_eq!(app.db.run(&successors.0).unwrap().status, "completed");
    assert_eq!(results(&app, &successors.0).len(), 1);
}
#[test]
fn real_due_scheduler_snapshots_completion_policy() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    app.db
        .save_routine(&db::Routine {
            id: "synthetic-schedule".into(),
            bot_id: bot.id.clone(),
            name: "Synthetic check".into(),
            prompt: "Check synthetic state".into(),
            interval_seconds: 60,
            next_run: db::now() - 1,
            enabled: true,
            schedule: None,
            run_at: None,
        })
        .unwrap();
    app.db.tick(db::now()).unwrap();
    let run = app.db.claim_bot(&bot.id).unwrap().unwrap();
    assert_eq!(
        policy::root(&app.db.0.lock().unwrap(), &run.id).unwrap(),
        Some(run.id.clone())
    );
    app.db.finish(&run.id, "completed", "", "").unwrap();
    assert_eq!(app.db.run(&run.id).unwrap().status, "failed");
}
#[test]
fn legacy_recovery_without_membership_is_repaired_from_the_server_root() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let root = scheduled(&app, &bot);
    finish(&app, &root, "failed", "", "Synthetic outage");
    let old = app.db.continue_task(&root).unwrap();
    {
        let c = app.db.0.lock().unwrap();
        c.execute("DELETE FROM routine_execution WHERE run_id=?", [&old])
            .unwrap();
        c.execute("DELETE FROM routine_runs WHERE run_id=?", [&old])
            .unwrap();
    }
    app.db
        .finish(&old, "failed", "", "Legacy recovery outage")
        .unwrap();
    let next = app.db.continue_task(&old).unwrap();
    assert_eq!(
        policy::root(&app.db.0.lock().unwrap(), &next).unwrap(),
        Some(root)
    );
    outcome(&app, &next, "quiet", "");
    finish(&app, &next, "completed", "", "");
    assert!(results(&app, &next).is_empty());
}
#[test]
fn occurrence_publication_receipt_prevents_a_second_public_report() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let root = scheduled(&app, &bot);
    outcome(&app, &root, "report", "Exact synthetic finding");
    finish(&app, &root, "completed", "", "");
    // Simulate a server recovery request after an uncertain completion receipt.
    app.db
        .0
        .lock()
        .unwrap()
        .execute("UPDATE runs SET status='interrupted' WHERE id=?", [&root])
        .unwrap();
    let next = app.db.continue_task(&root).unwrap();
    outcome(&app, &next, "report", "Exact synthetic finding");
    finish(&app, &next, "completed", "", "");
    assert_eq!(results(&app, &root).len(), 1);
    assert!(results(&app, &next).is_empty());
    assert!(
        !app.db.notifications(Some(0)).unwrap()["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v["run_id"] == next)
    );
}

#[test]
fn successful_terminal_reports_are_saved_once_for_every_provider_without_replaying_work() {
    for provider in [
        "claude-code",
        "codex",
        "openrouter",
        "custom-00000000-0000-4000-8000-000000000001",
        "kimi-code",
        "opencode",
        "opencode-go",
    ] {
        let app = tests::app();
        let bot = tests::bot(&app.db, provider);
        let id = scheduled(&app, &bot);
        app.db
            .event(
                &id,
                "tool_requested",
                json!({"tool":"artifact_update","call_id":"saved","args":{}}),
            )
            .unwrap();
        app.db
            .event(
                &id,
                "tool_result",
                json!({"tool":"artifact_update","call_id":"saved","failed":false}),
            )
            .unwrap();
        finish(
            &app,
            &id,
            "completed",
            "Draft saved. Please review before sending.",
            "",
        );
        finish(&app, &id, "completed", "Late duplicate callback", "");
        let run = app.db.run(&id).unwrap();
        assert_eq!(run.status, "completed");
        assert!(run.error.is_empty());
        assert_eq!(run.output, "Draft saved. Please review before sending.");
        assert_eq!(results(&app, &id).len(), 1);
        let c = app.db.0.lock().unwrap();
        assert_eq!(
            c.query_row(
                "SELECT outcome FROM routine_completion WHERE run_id=?",
                [&id],
                |r| r.get::<_, String>(0)
            )
            .unwrap(),
            "report"
        );
        assert_eq!(
            c.query_row(
                "SELECT count(*) FROM events WHERE run_id=? AND kind='tool_requested'",
                [&id],
                |r| r.get::<_, i64>(0)
            )
            .unwrap(),
            1
        );
    }
}

#[test]
fn terminal_text_cannot_hide_missing_output_failed_or_unfinished_actions() {
    for mode in [
        "empty",
        "marker",
        "failed",
        "uncertain",
        "pending",
        "missing_receipt",
        "provider_error",
    ] {
        let app = tests::app();
        let bot = tests::bot(&app.db, "claude-code");
        let id = scheduled(&app, &bot);
        match mode {
            "failed" => {
                app.db
                    .event(
                        &id,
                        "tool_result",
                        json!({"tool":"command_read","failed":true,"text":"Missing source"}),
                    )
                    .unwrap();
            }
            "uncertain" => {
                app.db
                    .event(
                        &id,
                        "tool_result",
                        json!({"tool":"computer_click","failed":false,"uncertain_effect":true}),
                    )
                    .unwrap();
            }
            "missing_receipt" => {
                app.db
                    .event(
                        &id,
                        "tool_requested",
                        json!({"tool":"artifact_update","call_id":"unknown"}),
                    )
                    .unwrap();
            }
            "provider_error" => {
                app.db
                    .event(
                        &id,
                        "provider_diagnostic",
                        json!({"status_notice":"provider_error","text":"Provider unavailable"}),
                    )
                    .unwrap();
            }
            "pending" => {
                app.db.0.lock().unwrap().execute("INSERT INTO approvals(id,run_id,tool,args,status) VALUES('pending',?,'test','{}','pending')",[&id]).unwrap();
            }
            _ => {}
        }
        let output = match mode {
            "empty" => "  ",
            "marker" => "<finish_quietly/>",
            _ => "Looks complete",
        };
        finish(&app, &id, "completed", output, "");
        assert_eq!(app.db.run(&id).unwrap().status, "failed", "{mode}");
        assert_eq!(
            app.db
                .0
                .lock()
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM routine_completion WHERE run_id=?",
                    [&id],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            0,
            "{mode}"
        );
    }
}

#[test]
fn legacy_bookkeeping_repair_preserves_history_and_does_not_replay_or_hide_real_failures() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "claude-code");
    for mode in [
        "report",
        "failed_tool",
        "empty",
        "superseded",
        "real_error",
        "already_published",
    ] {
        let id = scheduled(&app, &bot);
        let text = if mode == "empty" {
            ""
        } else {
            "Draft saved; review before sending."
        };
        if mode == "failed_tool" {
            app.db
                .event(
                    &id,
                    "tool_result",
                    json!({"tool":"command_read","failed":true,"text":"Source unavailable"}),
                )
                .unwrap();
        }
        // Reproduce the old finalization policy, retaining its provider receipt.
        app.db
            .event(&id, "routine_provider_final", json!({"text":text}))
            .unwrap();
        finish(
            &app,
            &id,
            "failed",
            text,
            if mode == "real_error" {
                "Actual provider outage"
            } else {
                policy::UNCLASSIFIED
            },
        );
        if mode == "superseded" {
            app.db.continue_task(&id).unwrap();
        }
        if mode == "already_published" {
            let prior = scheduled(&app, &bot);
            app.db
                .0
                .lock()
                .unwrap()
                .execute(
                    "INSERT INTO routine_publications VALUES(?,?)",
                    rusqlite::params![id, prior],
                )
                .unwrap();
        }
        let before = app
            .db
            .chat_messages(&app.db.run(&id).unwrap().chat_id)
            .unwrap();
        let count = app.db.events(&id).unwrap().len();
        app.db.save_bot_text(&bot.id,"memory","Keep the current project decision",None).unwrap();
        let chat_id=app.db.run(&id).unwrap().chat_id;
        let epoch_before=crate::continuity::store::epoch(&app.db.0.lock().unwrap(),&chat_id).unwrap();
        {
            let c = app.db.0.lock().unwrap();
            policy::repair_terminal_reports(&c).unwrap();
            policy::repair_terminal_reports(&c).unwrap();
        }
        let run = app.db.run(&id).unwrap();
        assert_eq!(crate::continuity::store::epoch(&app.db.0.lock().unwrap(),&chat_id).unwrap(),epoch_before,"Projection repair must not invalidate unrelated context");
        assert_eq!(crate::continuity::store::memory(&app.db,&run,"Keep the current project decision").unwrap(),json!("Keep the current project decision"));
        assert_eq!(
            run.status,
            if mode == "report" {
                "completed"
            } else {
                "failed"
            },
            "{mode}"
        );
        let after = app.db.chat_messages(&run.chat_id).unwrap();
        assert_eq!(before.len(), after.len());
        assert_eq!(
            before.iter().map(|m| m["seq"].clone()).collect::<Vec<_>>(),
            after.iter().map(|m| m["seq"].clone()).collect::<Vec<_>>()
        );
        assert_eq!(
            app.db.events(&id).unwrap().len(),
            count + usize::from(mode == "report")
        );
        if mode == "report" {
            assert_eq!(results(&app, &id)[0]["text"], text);
            assert!(run.error.is_empty());
        } else {
            assert_eq!(
                app.db
                    .0
                    .lock()
                    .unwrap()
                    .query_row(
                        "SELECT count(*) FROM routine_completion WHERE run_id=?",
                        [&id],
                        |r| r.get::<_, i64>(0)
                    )
                    .unwrap(),
                0,
                "{mode}"
            );
        }
    }
}

#[tokio::test]
async fn quiet_notes_are_private_idempotent_and_survive_context_reconstruction() {
    for provider in ["codex","claude-code","openrouter"] {
        let app=tests::app();let bot=tests::bot(&app.db,provider);let id=scheduled(&app,&bot);let run=app.db.run(&id).unwrap();
        for _ in 0..2 {runtime::call_tool(&app,&bot,&run,"finish_quietly",json!({"note":"Checked the assigned batch; no changed requests. No outbound action taken."})).await.unwrap();}
        assert!(policy::record_note(&app.db.0.lock().unwrap(),&id,&json!({"note":"Different conclusion"})).is_err());
        finish(&app,&id,"completed","No public recap","");
        assert!(results(&app,&id).is_empty());
        let next=app.db.run(&app.db.queue(&bot.id,"What changed?",0).unwrap()).unwrap();
        let context=crate::continuity::context(&app.db,&next).unwrap();
        assert!(context["recent_task_journal"].to_string().contains("No outbound action taken"));
        assert_eq!(app.db.0.lock().unwrap().query_row("SELECT count(*) FROM events WHERE run_id=? AND kind='background_note'",[id],|r|r.get::<_,i64>(0)).unwrap(),1);
    }
}
#[test]
fn invalid_or_public_notes_cannot_partially_finalize() {
    let app=tests::app();let bot=tests::bot(&app.db,"codex");let id=scheduled(&app,&bot);
    for args in [json!({"outcome":"quiet","note":false}),json!({"outcome":"quiet","note":""}),json!({"outcome":"quiet","note":"x".repeat(1001)}),json!({"outcome":"report","report":"hello","note":"private"})] {
        assert!(policy::complete(&app.db.0.lock().unwrap(),&id,&args).is_err());
    }
    assert_eq!(app.db.0.lock().unwrap().query_row("SELECT count(*) FROM routine_completion WHERE run_id=?",[&id],|r|r.get::<_,i64>(0)).unwrap(),0);
}

#[test]
fn conflicting_outcome_does_not_leave_an_internal_note() {
    let app=tests::app();let bot=tests::bot(&app.db,"codex");let id=scheduled(&app,&bot);
    let c=app.db.0.lock().unwrap();
    policy::complete(&c,&id,&json!({"outcome":"report","report":"A changed request needs attention"})).unwrap();
    assert!(policy::complete(&c,&id,&json!({"outcome":"quiet","note":"Nothing changed"})).is_err());
    assert_eq!(c.query_row("SELECT count(*) FROM events WHERE run_id=? AND kind='background_note'",[&id],|r|r.get::<_,i64>(0)).unwrap(),0);
}

#[tokio::test]
async fn unsuccessful_quiet_runs_never_supply_successful_internal_notes() {
    for status in ["failed","cancelled"] {
        let app=tests::app();let bot=tests::bot(&app.db,"codex");let id=scheduled(&app,&bot);let run=app.db.run(&id).unwrap();
        runtime::call_tool(&app,&bot,&run,"finish_quietly",json!({"note":"Private stale summary sentinel"})).await.unwrap();
        finish(&app,&id,status,"","Interrupted after checkpoint");
        let next=app.db.run(&app.db.queue(&bot.id,"What changed?",0).unwrap()).unwrap();
        assert!(!crate::continuity::context(&app.db,&next).unwrap()["recent_task_journal"].to_string().contains("Private stale summary sentinel"));
    }
}

#[test]
fn placeholder_reports_do_not_complete_checks_or_reach_chat() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    for kind in ["report", "error"] {
        let run = scheduled(&app, &bot);
        {
            let c = app.db.0.lock().unwrap();
            assert!(policy::complete(&c, &run, &json!({"outcome":kind,"report":"placeholder"})).is_err());
        }
        finish(&app,&run,"completed","Placeholder","");
        assert_eq!(app.db.run(&run).unwrap().status,"failed");
        assert!(results(&app,&run).is_empty());
        let items=app.db.notifications(Some(0)).unwrap();
        assert!(!items["items"].as_array().unwrap().iter().any(|n|n["run_id"]==run));
    }
    let real=scheduled(&app,&bot);
    outcome(&app,&real,"report","The document still has a placeholder.");
    finish(&app,&real,"completed","","");
    assert_eq!(results(&app,&real)[0]["text"],"The document still has a placeholder.");
}

#[test]
fn invalid_report_followed_by_empty_final_is_quiet_but_real_errors_still_surface() {
    let app=tests::app();
    let bot=tests::bot(&app.db,"codex");
    let run=scheduled(&app,&bot);
    app.db.event(&run,"tool_requested",json!({"tool":"routine_complete","call_id":"r","args":{"outcome":"error","report":"placeholder"}})).unwrap();
    app.db.event(&run,"tool_result",json!({"tool":"routine_complete","call_id":"r","failed":true})).unwrap();
    finish(&app,&run,"completed","","");
    assert_eq!(app.db.run(&run).unwrap().status,"failed");
    assert!(results(&app,&run).is_empty());

    let real=scheduled(&app,&bot);
    finish(&app,&real,"failed","placeholder","Mailbox access denied");
    assert!(results(&app,&real)[0]["text"].as_str().unwrap().contains("Mailbox access denied"));
}

#[test]
fn historical_placeholder_repair_keeps_original_receipts_and_ordinary_chat() {
    let app=tests::app();
    let bot=tests::bot(&app.db,"codex");
    let run=scheduled(&app,&bot);
    let ordinary=app.db.queue(&bot.id,"Say placeholder",0).unwrap();
    finish(&app,&ordinary,"completed","placeholder","");
    let c=app.db.0.lock().unwrap();
    c.execute("INSERT INTO routine_completion VALUES(?,'report','placeholder')",[&run]).unwrap();
    c.execute("UPDATE runs SET status='completed', output='placeholder' WHERE id=?",[&run]).unwrap();
    c.execute("INSERT INTO chat_messages(chat_id,sender,body,kind,run_id,created) SELECT chat_id,bot_id,'placeholder','result',id,1 FROM runs WHERE id=?",[&run]).unwrap();
    policy::repair_placeholder_messages(&c).unwrap();
    policy::repair_placeholder_messages(&c).unwrap();
    assert!(c.query_row("SELECT suppressed FROM chat_messages WHERE run_id=? AND kind='result'",[&run],|r|r.get::<_,bool>(0)).unwrap());
    assert_eq!(c.query_row("SELECT report FROM routine_completion WHERE run_id=?",[&run],|r|r.get::<_,String>(0)).unwrap(),"placeholder");
    drop(c);
    assert_eq!(results(&app,&ordinary)[0]["text"],"placeholder");
}

#[test]
fn monitor_visibility_keeps_passive_calls_private_but_preserves_review() {
    for origin in ["slack", "mail"] {
        let app = tests::app();
        let bot = tests::bot(&app.db, "codex");
        let id = scheduled(&app, &bot);
        let run = app.db.claim_bot(&bot.id).unwrap().unwrap();
        {
            let c = app.db.0.lock().unwrap();
            let sql = if origin == "slack" {
                "INSERT INTO slack_runs VALUES(?,'fixture')"
            } else {
                "INSERT INTO mail_runs VALUES(?,'fixture','mail')"
            };
            c.execute(sql, [&id]).unwrap();
            c.execute("UPDATE chats SET archived=1 WHERE id=?", [&run.chat_id]).unwrap();
            assert_eq!(policy::monitor_origin(&c, &id).unwrap(), Some(origin));
        }
        let mut args = json!({"toolkit":"gmail","tool_slug":"get_message","input":{},"read_only":true});
        let calls = || app.db.chat_messages(&run.chat_id).unwrap().into_iter()
            .filter(|m| m["kind"] == "connector_artifact").collect::<Vec<_>>();
        let read = crate::connector_artifacts::create(&app.db, &run, &args).unwrap();
        assert!(calls().is_empty());
        crate::connector_artifacts::complete(&app.db, &read, &json!({}), false).unwrap();
        assert!(calls().is_empty());
        assert!(app.db.chat(&run.chat_id).unwrap().archived);
        assert_eq!(crate::connector_artifacts::record(&app.db.0.lock().unwrap(), &read).unwrap()["status"], "completed");

        let review = crate::connector_artifacts::create(&app.db, &run, &args).unwrap();
        args["artifact_id"] = json!(review);
        app.db.request_approval(&id, "connector_execute", &args).unwrap();
        assert!(!app.db.chat(&run.chat_id).unwrap().archived);
        assert_eq!(calls().len(), 1);
        assert_eq!(calls()[0]["connector_artifact"]["status"], "pending");
        crate::chats::repair_projection(&app.db.0.lock().unwrap()).unwrap();
        assert_eq!(calls().len(), 1);
    }
}

#[test]
fn monitor_visibility_repairs_only_confirmed_slack_delivery_on_recovery() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    {
        let c = app.db.0.lock().unwrap();
        c.execute("INSERT INTO slack_runs VALUES(?,'fixture')", [&id]).unwrap();
        c.execute("INSERT INTO connector_artifacts(id,run_id,chat_id,bot_id,body,status,created)
                   SELECT 'post',id,chat_id,bot_id,?,'completed',created FROM runs WHERE id=?",
                  rusqlite::params![json!({"connector":"slack","tool":"slack.slack_send_message"}).to_string(), id]).unwrap();
        c.execute("INSERT INTO chat_messages(chat_id,sender,body,kind,run_id,created)
                   SELECT chat_id,bot_id,'post','connector_artifact',id,created FROM runs WHERE id=?", [&id]).unwrap();
    }
    finish(&app, &id, "failed", "", "Unrelated failure remains visible");
    assert_eq!(results(&app, &id).len(), 1);
    let next = app.db.continue_task(&id).unwrap();
    let chat = app.db.run(&id).unwrap().chat_id;
    assert_eq!(policy::monitor_origin(&app.db.0.lock().unwrap(), &next).unwrap(), Some("slack"));
    let cursor = app.db.notifications(None).unwrap()["cursor"].as_i64().unwrap();
    finish(&app, &next, "completed", "SLACKRECAP confirmed", "");
    assert!(results(&app, &next).is_empty());
    assert_eq!(app.db.notifications(Some(cursor)).unwrap()["items"], json!([]));
    {
        let c = app.db.0.lock().unwrap();
        c.execute("INSERT INTO chat_messages(chat_id,sender,body,kind,run_id,created)
                   SELECT chat_id,bot_id,output,'result',id,created FROM runs WHERE id=?", [&next]).unwrap();
        for _ in 0..2 {
            crate::chats::repair_projection(&c).unwrap();
        }
        assert_eq!(crate::message_search::local(&c, "SLACKRECAP").unwrap()["matches"], json!([]));
    }
    assert!(app.db.chat_messages(&chat).unwrap().iter().all(|m| m["kind"] != "connector_artifact"));
    assert!(results(&app, &next).is_empty());
    assert_eq!(results(&app, &id).len(), 1);
    assert_eq!(app.db.run(&next).unwrap().output, "SLACKRECAP confirmed");
}

#[test]
fn monitor_visibility_preserves_separate_requested_alert_after_slack_delivery() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    let id = scheduled(&app, &bot);
    let alert = json!({"outcome":"report","notify_owner":true,"report":"A decision is needed today"});
    {
        let c = app.db.0.lock().unwrap();
        assert!(policy::complete(&c, &id, &alert).is_err());
        c.execute("INSERT INTO slack_runs VALUES(?,'fixture')", [&id]).unwrap();
        c.execute("INSERT INTO connector_artifacts(id,run_id,chat_id,bot_id,body,status,created)
                   SELECT 'reply',id,chat_id,bot_id,?,'completed',created FROM runs WHERE id=?",
                  rusqlite::params![json!({"connector":"slack","tool":"slack.slack_send_message"}).to_string(), id]).unwrap();
        policy::complete(&c, &id, &alert).unwrap();
        policy::complete(&c, &id, &alert).unwrap();
        assert!(!policy::slack_recap(&c, &id).unwrap());
    }
    finish(&app, &id, "completed", "", "");
    crate::chats::repair_projection(&app.db.0.lock().unwrap()).unwrap();
    assert_eq!(results(&app, &id).len(), 1);
    assert_eq!(app.db.notifications(Some(0)).unwrap()["items"].as_array().unwrap().len(), 1);
}

#[test]
fn monitor_visibility_preserves_alerts_direct_sends_and_health_failures() {
    let app = tests::app();
    let bot = tests::bot(&app.db, "codex");
    for (origin, action) in [("direct", "slack_send_message"), ("slack", "slack.slack_send_message_draft"), ("mail", "slack_send_message")] {
        let id = if origin == "direct" { app.db.queue(&bot.id, "Send a Slack message", 0).unwrap() } else { scheduled(&app, &bot) };
        {
            let c = app.db.0.lock().unwrap();
            if origin == "slack" {
                c.execute("INSERT INTO slack_runs VALUES(?,'fixture')", [&id]).unwrap();
            } else if origin == "mail" {
                c.execute("INSERT INTO mail_runs VALUES(?,'fixture','mail')", [&id]).unwrap();
            }
            c.execute("INSERT INTO connector_artifacts(id,run_id,chat_id,bot_id,body,status,created)
                       SELECT id,id,chat_id,bot_id,?,'completed',created FROM runs WHERE id=?",
                      rusqlite::params![json!({"connector":"slack","tool":action}).to_string(), id]).unwrap();
        }
        finish(&app, &id, "completed", "A reply needs your attention", "");
        assert_eq!(results(&app, &id).len(), 1);
    }
    let health = app.db.queue(&bot.id, "Monitor health", 0).unwrap();
    app.db.0.lock().unwrap().execute("INSERT INTO mail_runs VALUES(?,'fixture','health')", [&health]).unwrap();
    assert_eq!(policy::monitor_origin(&app.db.0.lock().unwrap(), &health).unwrap(), None);
    finish(&app, &health, "failed", "", "Reconnect your inbox");
    assert_eq!(results(&app, &health).len(), 1);
}
