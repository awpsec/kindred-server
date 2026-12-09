use crate::{
    db::{Bot, Run},
    runtime::{self, App, Shared},
    vm,
};
use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, HashSet},
    process::Stdio,
    time::Duration,
};
use tokio::io::BufReader;

const HELPER: &str = "/usr/local/lib/kindred/provider-cli.py";
#[derive(Debug)]
struct MissingContext;
impl std::fmt::Display for MissingContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { write!(f,"Saved provider context is unavailable before input") }
}
impl std::error::Error for MissingContext {}
pub(crate) const CLAUDE_SESSION_EXPIRED: &str = "Claude could not refresh its sign-in session. Reconnect Claude in Settings → Connections, then continue this task.";
pub(crate) const CLAUDE_USAGE_LIMIT: &str = "Claude has reached its subscription usage limit. Wait for the limit to reset or choose another configured provider, then continue this task. No alternate provider was used.";

fn claude_usage_limit(provider: &str, frame: &Value) -> bool {
    provider == "claude-code" && frame["is_error"] == true
        && frame["text"].as_str().is_some_and(|text| {
            let text = text.trim().to_ascii_lowercase();
            ["you've hit your session limit", "you've hit your weekly limit", "you've hit your usage limit"]
                .iter().any(|prefix| text.starts_with(prefix))
        })
}

fn expired_claude_session(provider: &str, frame: &Value) -> bool {
    provider == "claude-code"
        && frame["is_error"] == true
        && frame["text"].as_str().is_some_and(|text| {
            text.trim().starts_with("Failed to authenticate: OAuth session expired and could not be refreshed")
        })
}
pub async fn action(
    State(app): State<Shared>,
    Path((provider, action)): Path<(String, String)>,
    Json(mut v): Json<Value>,
) -> Result<Json<Value>, crate::web::Error> {
    Ok(Json(account(&app, &provider, &action, &mut v).await?))
}
fn helper_command(provider: &str, action: &str, slot: &str) -> Result<String> {
    if slot.is_empty() {
        return Ok(format!("python3 {HELPER} {action} {provider}"));
    }
    ensure!(
        provider == "claude-code"
            && uuid::Uuid::parse_str(slot).is_ok_and(|id| id.to_string() == slot),
        "Invalid Claude account"
    );
    Ok(format!(
        "python3 {HELPER} scoped {slot} {action} {provider}"
    ))
}

async fn account(app: &Shared, provider: &str, action: &str, v: &mut Value) -> Result<Value> {
    let slot = match v.get("account_id") {
        Some(value) => value.as_str().context("Invalid account ID")?.to_owned(),
        None => String::new(),
    };
    if provider != "grok" { crate::provider_accounts::check_slot(&app.db.0.lock().unwrap(),provider,&slot)?; }
    let grok_id = if provider == "grok" {
        let value = v["account_id"].as_str().context("Choose a Grok account")?;
        let id = uuid::Uuid::parse_str(value).context("Invalid Grok account")?;
        ensure!(value == id.to_string(), "Invalid Grok account");
        ensure!(matches!(action, "login" | "logout" | "models" | "usage" | "account"), "Unsupported Grok account action");
        Some(id)
    } else {
        None
    };
    ensure!(
        matches!(provider, "claude-code" | "kimi-code" | "grok")
            && (matches!(action, "account" | "models" | "usage" | "login" | "logout")
                || (provider == "claude-code"
                    && matches!(
                        action,
                        "login-status" | "login-complete" | "login-cancel" | "connectors"
                    ))),
        "Unsupported provider action"
    );
    if action != "login"
        && let Some(status) = vm::provider_unavailable(&app.config.vm, provider).await?
    {
        return Ok(status);
    }
    if action == "login" {
        vm::ensure_running(&app.config.vm).await?;
    }
    if grok_id.is_none() && matches!(action,"login" | "logout" | "login-complete") {
        crate::harness_context::connection_changed(&app.db,provider,&slot)?;
    }
    // Headless authentication needs no display or reservation.
    let selected=if action=="login" && matches!(provider, "kimi-code" | "grok") {
        let identity=crate::web::screen_selection(app,v["bot_id"].as_str().unwrap_or("")).await?;
        ensure!(app.screen_lock(identity.slot).try_lock().is_ok(),"This bot computer is busy. Try again when its task finishes.");
        v["slot"]=json!(identity.slot);
        Some(identity)
    } else {None};
    let _ownership=if let Some(identity)=&selected {
        let guard=app.screen_ownership_lock(identity.slot).read_owned().await;
        ensure!(app.db.screen_identity(&identity.owner,identity.slot)?==*identity,"This computer ownership changed");
        Some(guard)
    } else {None};
    let mut cmd=vm::ssh(&app.config.vm);
    let tail = if let Some(id) = grok_id {
        let operation = if action == "login" { "open-login" } else { action };
        format!("python3 /usr/local/lib/kindred/grok-account.py {operation} {id}")
    } else {
        helper_command(provider,action,&slot)?
    };
    if let Some(identity)=&selected {cmd.arg(crate::screen_capacity::command(identity,"dispatch",None,&tail));}
    else {cmd.arg(tail);}
    let result=vm::capture(cmd,Some(serde_json::to_vec(v)?),35,512*1024).await
        .context("The provider CLI is unavailable. Install the selected provider runtime in the bot VM")?;
    let result: Value = serde_json::from_slice(&result)?;
    ensure!(
        result["type"] != "error",
        "The provider could not complete this account action"
    );
    if provider == "claude-code" {
        if action == "connectors" {
            crate::connector_policy::catalogue_slot(
                &app.db,"claude-account",&slot,
                runtime::string(&result, "account_key")?,
                &result["data"],
            )?;
        }
        if action == "logout" {
            crate::connector_policy::clear_catalogue_slot(&app.db,"claude-account",&slot)?;
        }
    }
    Ok(result)
}
// Model silence and native connector execution are different phases. A native
// call gets a fixed one-hour deadline; intervening frames cannot renew it.
fn frame_timeout(ready: bool, request_seconds: u64, oldest_native: Option<Duration>) -> Duration {
    oldest_native.map(|elapsed| Duration::from_secs(3600).saturating_sub(elapsed))
        .unwrap_or_else(|| Duration::from_secs(if ready { request_seconds } else { 60 }))
}

pub async fn run(app: &App, bot: &Bot, run: &Run) -> Result<String> {
    ensure!(
        matches!(bot.provider.as_str(), "claude-code" | "kimi-code"),
        "Unsupported subscription provider"
    );
    ensure!(
        bot.reasoning_effort.is_empty()
            || (bot.provider == "claude-code"
                && matches!(
                    bot.reasoning_effort.as_str(),
                    "low" | "medium" | "high" | "xhigh" | "max"
                )),
        "Choose the provider default thinking level for this subscription"
    );
    let context_enabled = if bot.provider == "claude-code" {
        let mut probe = vm::ssh(&app.config.vm);
        probe.arg(format!("python3 {HELPER} context-capabilities"));
        // Managed computers synchronize the bridge before work. An externally
        // managed computer can still have the older bridge: keep its complete
        // original prompt until maintenance upgrades it. Never send split input
        // or consume a checkpoint unless the capability is confirmed first.
        vm::capture(probe,None,20,4096).await.ok()
            .and_then(|bytes|serde_json::from_slice::<Value>(&bytes).ok())
            .is_some_and(|v|v["context_protocol"]==1 && v["providers"].as_array().is_some_and(|p|p.iter().any(|v|v=="claude-code")))
    } else { false };
    for attempt in 0..2 {
        let mut cmd = vm::ssh(&app.config.vm);
        cmd.arg(helper_command(&bot.provider,"worker",crate::provider_accounts::slot(bot))?);
        let child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true).spawn()?;
        match run_child_context(app,bot,run,child,context_enabled).await {
            Err(error) if attempt == 0 && error.downcast_ref::<MissingContext>().is_some() => continue,
            result => return result,
        }
    }
    unreachable!()
}
#[cfg(test)]
async fn run_child(app:&App,bot:&Bot,run:&Run,child:tokio::process::Child)->Result<String> {
    run_child_context(app,bot,run,child,false).await
}
async fn run_child_context(app:&App,bot:&Bot,run:&Run,mut child:tokio::process::Child,context_enabled:bool)->Result<String> {
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let tools = crate::tool_catalog::advertised(app, bot, run);
    let allowed: HashSet<_> = tools
        .iter()
        .chain(crate::tool_catalog::available(app,bot,run).iter())
        .filter_map(|t| t["name"].as_str().map(str::to_owned))
        .collect();
    let prepared = if context_enabled {Some(crate::harness_context::prepare(app,bot,run,&tools,None,"claude-cli-context-v1",&json!({"effort":bot.reasoning_effort}))?)} else {None}
        .filter(|p|p.retention_enabled());
    // Claude Code takes image blocks; Kimi Code receives the saved file paths only.
    let vision=bot.provider=="claude-code";
    let attached=crate::attachment_input::prepare(app,run,&crate::attachment_input::run_files(&app.db,run)?,vision).await;
    let mut start=json!({"type":"start","protocol":1,"followup_protocol":1,"provider":bot.provider,"model":bot.model,"reasoning_effort":bot.reasoning_effort,
        "instructions":if let Some(p)=&prepared {p.instructions.clone()} else {runtime::instructions_for(app,bot,run,&tools,None)?},"prompt":attached.prompt(&run.prompt),"images":attached.images,"tools":tools,"max_steps":app.config.max_steps});
    if let Some(p)=&prepared {
        start["context_protocol"]=json!(1);start["context_session_id"]=json!(p.session_id);
        start["context_resume"]=json!(p.resumed);start["live_context"]=json!(p.live_context);
    }
    crate::pi::send(&mut input,start).await?;
    let mut followup_offer:Option<String>=None;
    let mut initial_boundary=false;
    let mut ready = false;
    let mut text = String::new();
    let mut final_reply = String::new();
    // After Kindred tells the model to stop for a steered message, its closing
    // words only hand over the turn ("your message is landing"). Keep them out
    // of the chat; post them only if no follow-up turn actually starts.
    let mut yielding = false;
    let mut held: Vec<String> = Vec::new();
    let mut calls = HashSet::new();
    let mut connector_tools: HashMap<String, String> = HashMap::new();
    let mut connector_rows: Vec<Value> = Vec::new();
    let mut connector_account = String::new();
    let mut connector_calls: HashMap<String, Value> = HashMap::new();
    let mut connector_started: HashMap<String, tokio::time::Instant> = HashMap::new();
    loop {
        let native_elapsed = connector_started.values().map(|at| at.elapsed()).max();
        // timeout(0, ready_future) can still return a ready frame. Check the
        // deadline explicitly so a busy stream cannot keep an overdue call alive.
        ensure!(native_elapsed.is_none_or(|elapsed| elapsed < Duration::from_secs(3600)),
            "A native connector call exceeded its execution limit. Its external outcome is unknown; check it before continuing.");
        let frame = tokio::time::timeout(
            frame_timeout(ready, app.config.request_timeout_seconds, native_elapsed),
            crate::pi::read(&mut output),
        )
        .await
        .context(if native_elapsed.is_some() {
            "A native connector call exceeded its execution limit. Its external outcome is unknown; check it before continuing."
        } else { "Subscription provider timed out" })??;
        match frame["type"].as_str().unwrap_or("") {
            "connector_catalogue"
                if !ready && bot.provider == "claude-code" && connector_account.is_empty() =>
            {
                connector_account = runtime::string(&frame, "account_key")?.to_string();
                crate::provider_inbox::verify_catalogue(
                    &app.db,
                    bot,
                    run,
                    &connector_account,
                    &frame["connectors"],
                )?;
                crate::connector_policy::catalogue_slot(
                    &app.db,"claude-account",crate::provider_accounts::slot(bot),
                    &connector_account,
                    &frame["connectors"],
                )?;
                connector_rows = frame["connectors"].as_array().unwrap().clone();
                let context = crate::connector_policy::prepare(app, bot, run).await?;
                crate::pi::send(
                    &mut input,
                    json!({"type":"tool_result","id":"connector-context","result":context}),
                )
                .await?;
            }
            "ready" => {
                ensure!(
                    !ready
                        && frame["protocol"] == 1
                        && frame["provider"] == bot.provider
                        && frame["model"] == bot.model
                        && frame["reasoning_effort"].as_str().unwrap_or("") == bot.reasoning_effort,
                    "Unexpected subscription provider handshake"
                );
                if let Some(p)=&prepared {
                    ensure!(frame["context_protocol"]==1 && frame["context_session_id"].as_str()==Some(p.session_id.as_str()),
                        "Provider context handshake did not match this conversation");
                }
                ready = true;
                if let Some(rows) = frame["connectors"].as_array() {
                    ensure!(
                        !connector_account.is_empty() && rows == &connector_rows,
                        "Connector catalogue changed during startup"
                    );
                    ensure!(
                        bot.provider == "claude-code" && rows.len() <= 200,
                        "Invalid connector catalogue"
                    );
                    for row in rows {
                        ensure!(
                            row["origin"] == "claude-account",
                            "Invalid connector origin"
                        );
                        let connection = runtime::string(row, "name")?;
                        ensure!(
                            connection.starts_with("claude.ai ") && connection.len() <= 200,
                            "Invalid connector name"
                        );
                        for tool in row["tools"].as_array().context("Missing connector tools")? {
                            let tool = tool.as_str().context("Invalid connector tool")?;
                            ensure!(
                                row["status"] == "connected"
                                    && tool.starts_with("mcp__claude_ai_")
                                    && tool.len() <= 512
                                    && connector_tools
                                        .insert(tool.into(), connection.into())
                                        .is_none(),
                                "Invalid connector tool catalogue"
                            );
                        }
                    }
                    app.db.event(&run.id, "connectors_discovered", json!({"provider":bot.provider,"origin":"claude-account","connections":rows}))?;
                }
                app.db.event(
                    &run.id,
                    "model_selected",
                    json!({"provider":bot.provider,"model":bot.model,"reasoning_effort":bot.reasoning_effort,"harness":"official-cli","tool_bridge_verified":frame["tool_bridge_verified"],"tool_count":frame["tool_count"]}),
                )?;
            }
            "assistant" if ready || frame["is_error"] == true => {
                let part = runtime::string(&frame, "text")?;
                if frame["is_error"] == true {
                    ensure!(part.len() < 512 * 1024, "Provider output limit reached");
                    app.db.event(
                        &run.id,
                        "provider_diagnostic",
                        json!({"text":part,"status_notice":"provider_error"}),
                    )?;
                    // This is an explicit terminal authentication failure, not
                    // silence to wait four minutes for and retry five times.
                    if expired_claude_session(&bot.provider, &frame) {
                        bail!(CLAUDE_SESSION_EXPIRED);
                    }
                    if claude_usage_limit(&bot.provider, &frame) {
                        bail!(CLAUDE_USAGE_LIMIT);
                    }
                    continue;
                }
                ensure!(
                    text.len() + part.len() < 512 * 1024,
                    "Provider output limit reached"
                );
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(part);
                final_reply = part.to_owned();
                if yielding {
                    held.push(part.to_owned());
                    app.db.event(&run.id, "yield_note", json!({"text":part}))?;
                    continue;
                }
                // The CLI bridge has no native phase field. Its verified complete
                // frame identifies the final reply; until then these are updates.
                app.db.event(&run.id, "assistant", json!({"text":part,"phase":"commentary"}))?;
            }
            "usage" if ready => crate::provider_accounts::record(app, bot, run, &frame)?,
            "connector_approval" if ready && bot.provider == "claude-code" => {
                ensure!(
                    !app.db.cancelled(&run.id) && !app.db.turn_deferred(&run.id)?,
                    "Run cannot execute tools"
                );
                let id = runtime::string(&frame, "id")?;
                let reply_id = runtime::string(&frame, "reply_id")?;
                let name = runtime::string(&frame, "name")?;
                let connection = connector_tools
                    .get(name)
                    .context("Unverified Claude connector")?;
                let force = frame["force"] == true;
                let row = connector_rows
                    .iter()
                    .find(|r| r["name"] == *connection)
                    .context("Missing connector identity")?;
                let mut args = json!({"origin":"claude-account","account_key":connector_account,"connector_key":row["connector_key"],"forced":force,"connection":connection,"tool_name":name,"input":frame["args"],
                    "approval_reason":if force {"Claude or the connector requires explicit approval for this call."} else {"Kindred bot approval preference"}});
                crate::provider_inbox::guard_tool(&app.db, run, "claude_connector", &args)?;
                ensure!(
                    id.len() <= 512
                        && reply_id
                            == format!(
                                "{}{}",
                                if force { "permission-" } else { "connector-" },
                                id
                            ),
                    "Invalid connector call identity"
                );
                if force {
                    let previous = connector_calls
                        .get(id)
                        .context("Connector permission without a call")?;
                    ensure!(
                        previous["tool_name"] == name
                            && previous["input"] == frame["args"]
                            && previous["forced"] != true,
                        "Changed connector permission request"
                    );
                    // Permission review is a human wait, not connector execution.
                    connector_started.remove(id);
                    args["artifact_id"] = previous["artifact_id"].clone();
                    connector_calls.get_mut(id).unwrap()["forced"] = json!(true);
                } else {
                    ensure!(
                        calls.insert(format!("connector-{id}"))
                            && (app.config.max_steps == 0 || calls.len() <= app.config.max_steps),
                        "Connector step limit"
                    );
                    crate::provider_retry::check_tool_budget(app, run)?;
                    args["artifact_id"] =
                        json!(crate::connector_artifacts::create(&app.db, run, &args)?);
                    connector_calls.insert(id.into(), args.clone());
                    app.db.event(
                        &run.id,
                        "tool_requested",
                        json!({"tool":"claude_connector","args":args,"call_id":id}),
                    )?;
                }
                let decision = crate::connector_artifacts::review(
                    app,
                    bot,
                    run,
                    "claude_connector",
                    &mut args,
                    force,
                )
                .await;
                let (approved, message) = match decision {
                    Ok(allowed) => (allowed, String::new()),
                    Err(error) => (false, error.to_string()),
                };
                connector_calls.insert(id.into(), args.clone());
                ensure!(!app.db.cancelled(&run.id), "Run cancelled");
                if approved {
                    connector_started.insert(id.into(), tokio::time::Instant::now());
                    crate::connector_artifacts::dispatch(&app.db, run, &args)?;
                    app.db.event(
                        &run.id,
                        "tool_started",
                        json!({"tool":"claude_connector","args":args,"call_id":id}),
                    )?;
                }
                crate::pi::send(
                    &mut input,
                    json!({"type":"tool_result","id":reply_id,"result":{"approved":approved,"updated_input":args["input"],"message":message}}),
                )
                .await?;
            }
            "connector_result" if ready && bot.provider == "claude-code" => {
                let id = runtime::string(&frame, "id")?;
                connector_started.remove(id);
                let args = connector_calls
                    .remove(id)
                    .context("Unexpected connector execution receipt")?;
                let output = runtime::string(&frame, "text")?;
                ensure!(output.len() <= 1024 * 1024, "Connector output limit");
                app.db.event(&run.id, "tool_result", json!({"tool":"claude_connector","args":args,"call_id":id,"text":output,"failed":frame["failed"] == true}))?;
                let parsed = serde_json::from_str::<Value>(output)
                    .unwrap_or_else(|_| json!({"text":output}));
                crate::connector_artifacts::complete(
                    &app.db,
                    args["artifact_id"]
                        .as_str()
                        .context("Connector card missing")?,
                    &parsed,
                    frame["failed"] == true,
                )?;
            }
            "tool_call" if ready => {
                ensure!(!app.db.cancelled(&run.id), "Run cancelled");
                let id = runtime::string(&frame, "id")?;
                let name = runtime::string(&frame, "name")?;
                ensure!(
                    id.len() <= 512
                        && calls.insert(id.to_owned())
                        && (app.config.max_steps == 0 || calls.len() <= app.config.max_steps)
                        && allowed.contains(name),
                    "Invalid provider tool request"
                );
                crate::provider_retry::check_tool_budget(app, run)?;
                let mut result = if name != "set_task_title" && app.db.user_turn_waiting(run)? {
                    app.db.event(&run.id,"user_update_boundary",json!({"tool":name,"call_id":id,"action_started":false}))?;
                    yielding = true;
                    json!({"failed":true,"text":"This tool was not executed: the user sent a new message. End this conversational turn now without further tools or a completion claim. Kindred will deliver the exact message as the next user turn in this same session. Preserve completed actions and continue only work consistent with that message."})
                } else {
                    runtime::call_tool(app, bot, run, name, frame["args"].clone())
                        .await
                        .unwrap_or_else(|e| json!({"text":e.to_string(),"failed":true}))
                };
                if result["deferred_question"] == true
                    || result["finish_quietly"] == true || result["routine_complete"] == true
                    || result["deferred_process"] == true
                {
                    if let Some(offer)=followup_offer.take(){app.db.defer_followup(run,&offer)?;}
                    return Ok(String::new());
                }
                // A send may arrive while the tool is executing. Preserve its
                // actual result, then ask for the safe boundary immediately.
                if app.db.user_turn_waiting(run)? {
                    result["kindred_turn_control"] = json!({"yield_for_user_message":true,"instruction":"End this conversational turn now. A user update will follow through the user channel; do not start more tools or repeat the completed tool."});
                    // Naming the task is not work; its following words still answer.
                    yielding = name != "set_task_title";
                }
                crate::pi::send(
                    &mut input,
                    json!({"type":"tool_result","id":id,"result":result}),
                )
                .await?;
            }
            "turn_complete" if ready => {
                let input_id=runtime::string(&frame,"input_id")?;
                ensure!(!(input_id=="initial"&&initial_boundary),"Repeated subscription initial completion");initial_boundary=true;
                ensure!(input_id==followup_offer.as_deref().unwrap_or("initial"),"Unmatched subscription follow-up completion");
                let yielded=std::mem::take(&mut held);yielding=false;
                if yielded.is_empty(){crate::progress_updates::finish_message(&app.db,&run.id,&final_reply)?;}
                if let Some(offer)=followup_offer.take(){app.db.complete_followup_turn(run,&offer)?;}
                ensure!(!app.account_disabled(),"This account is disabled");
                let offer=app.db.offer_followups(run)?;
                if offer.is_none()&&!yielded.is_empty(){
                    // The steered message did not arrive after all; nothing replaces these words.
                    for part in &yielded {app.db.event(&run.id,"assistant",json!({"text":part,"phase":"commentary"}))?;}
                    crate::progress_updates::finish_message(&app.db,&run.id,&final_reply)?;
                }
                let decision=if let Some(offer)=&offer {
                    let attached=crate::attachment_input::prepare(app,run,&crate::attachment_input::offer_files(offer),bot.provider=="claude-code").await;
                    json!({"type":"turn_decision","id":format!("turn-{input_id}"),"offer_id":offer["id"],"prompt":attached.prompt(&crate::conversation_updates::followup_prompt(offer)?),"images":attached.images})
                } else {json!({"type":"turn_decision","id":format!("turn-{input_id}"),"finish":true})};
                if let Some(offer)=&offer {app.db.event(&run.id,"followup_parent_completed",json!({"offer_id":offer["id"],"output":final_reply}))?;app.db.dispatch_followup(run,runtime::string(offer,"id")?)?;}
                crate::pi::send(&mut input,decision).await?;
                if let Some(offer)=offer {let id=runtime::string(&offer,"id")?;app.db.followup_transported(run,id)?;followup_offer=Some(id.into());}
            }
            "complete" if ready => {
                ensure!(followup_offer.is_none(),"Follow-up turn did not complete");
                for part in std::mem::take(&mut held) {app.db.event(&run.id,"assistant",json!({"text":part,"phase":"commentary"}))?;}
                crate::provider_inbox::verify_success(&app.db, run)?;
                ensure!(
                    connector_calls.is_empty(),
                    "Connector execution receipt missing"
                );
                ensure!(
                    frame["output"].as_str() == Some(text.as_str()),
                    "Provider completion did not match its output"
                );
                if text.trim().is_empty() {
                    if let Some(error) = crate::providers::routine_empty_error(app, run)? {
                        return Err(crate::routine_recovery::Unclassified(error).into());
                    }
                }
                ensure!(
                    !text.trim().is_empty() || !calls.is_empty(),
                    "Provider completed without a result"
                );
                crate::progress_updates::finish_message(&app.db, &run.id, &final_reply)?;
                if let Some(p)=&prepared {
                    if frame["context_checkpoint"]["session_id"].as_str()==Some(p.session_id.as_str()) {
                        // The helper emits a checkpoint only after its native CLI
                        // has exited cleanly and flushed its own transcript.
                        let _=crate::harness_context::complete(app,bot,run,p,&frame["context_checkpoint"]);
                    }
                }
                return Ok(final_reply);
            }
            "error" if context_enabled && !ready && calls.is_empty() && connector_calls.is_empty()
                && frame["code"]=="context_unavailable" && frame["context_pre_input"]==true && frame["context_protocol"]==1 => {
                // A cache miss before any input is a fresh bootstrap, not a
                // retry of a task or an external action.
                return Err(MissingContext.into());
            }
            "error" if frame["code"] == "tool_bridge_unavailable" => bail!(
                "Claude could not connect to Kindred tools. This task did not continue without tools. Retry when the bot computer is available."
            ),
            "error" if frame["code"] == "provider_configuration" => bail!(
                "The selected subscription model or thinking level is unavailable. Check this bot's provider settings."
            ),
            "error" => bail!(
                "The subscription provider could not complete this task. Check its official CLI connection and quota; no alternate provider was used."
            ),
            _ => bail!("Unexpected subscription provider frame"),
        }
    }
}

#[cfg(all(test, unix))]
pub(crate) async fn routine_protocol_fixture(app: &App, bot: &Bot, run: &Run, script: &str) -> Result<String> {
    let child = tokio::process::Command::new("python3")
        .args(["-u", "-c", script])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit())
        .kill_on_drop(true).spawn()?;
    run_child(app, bot, run, child).await
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[tokio::test]
    async fn attached_images_reach_claude_as_native_input_and_kimi_as_saved_files() {
        for (provider,expected_images) in [("claude-code",1usize),("kimi-code",0)] {
            let app=crate::tests::app();let bot=crate::tests::bot(&app.db,provider);
            let chat=format!("dm-{}",bot.id);
            // Queuing creates the direct chat; finish that run so the message below starts its own.
            app.db.queue(&bot.id,"Earlier request",0).unwrap();
            let earlier=app.db.claim_bot(&bot.id).unwrap().unwrap();app.db.finish(&earlier.id,"completed","Done","").unwrap();
            let mut png=Vec::new();
            image::DynamicImage::ImageRgb8(image::RgbImage::new(3,2)).write_to(&mut std::io::Cursor::new(&mut png),image::ImageFormat::Png).unwrap();
            use base64::Engine;
            let file=app.db.upload_file(&chat,"audit.png",&base64::engine::general_purpose::STANDARD.encode(&png)).unwrap();
            app.db.chat_send_files(&chat,"Add this screenshot to the report",&[],&[file["id"].as_str().unwrap().to_string()]).unwrap();
            let run=app.db.claim_bot(&bot.id).unwrap().unwrap();
            let script=format!(r#"import sys,json
r=json.loads(sys.stdin.readline())
assert r['prompt'].startswith('Add this screenshot to the report'), r['prompt']
assert 'Files the user attached to this message' in r['prompt'] and 'audit.png' in r['prompt'], r['prompt']
assert len(r['images'])=={expected_images}, r['images']
assert all(i.startswith('data:image/png;base64,') for i in r['images'])
print(json.dumps({{'type':'ready','protocol':1,'provider':r['provider'],'model':r['model'],'reasoning_effort':r['reasoning_effort']}}),flush=True)
print(json.dumps({{'type':'assistant','text':'Seen'}}),flush=True)
print(json.dumps({{'type':'complete','output':'Seen'}}),flush=True)
"#);
            let child=tokio::process::Command::new("python3").args(["-u","-c",&script])
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).kill_on_drop(true).spawn().unwrap();
            assert_eq!(run_child_context(&app,&bot,&run,child,false).await.unwrap(),"Seen",
"{provider}");
        }
    }
    #[tokio::test]
    async fn legacy_helper_receives_complete_context_without_session_extension() {
        let app=crate::tests::app();let bot=crate::tests::bot(&app.db,"claude-code");
        app.db.queue(&bot.id,"Original user request",0).unwrap();let run=app.db.claim_bot(&bot.id).unwrap().unwrap();
        let script=r#"import sys,json
r=json.loads(sys.stdin.readline())
assert '# Current Kindred task context' in r['instructions']
assert '# Live Kindred context' in r['instructions']
assert r['prompt']=='Original user request'
assert 'context_protocol' not in r and 'context_session_id' not in r and 'live_context' not in r
print(json.dumps({'type':'ready','protocol':1,'provider':r['provider'],'model':r['model'],'reasoning_effort':r['reasoning_effort']}),flush=True)
print(json.dumps({'type':'assistant','text':'Legacy completed'}),flush=True)
print(json.dumps({'type':'complete','output':'Legacy completed'}),flush=True)
"#;
        let child=tokio::process::Command::new("python3").args(["-u","-c",script])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).kill_on_drop(true).spawn().unwrap();
        assert_eq!(run_child_context(&app,&bot,&run,child,false).await.unwrap(),"Legacy completed");
        let count:i64=app.db.0.lock().unwrap().query_row("SELECT COUNT(*) FROM harness_contexts",[],|r|r.get(0)).unwrap();assert_eq!(count,0);
    }
    #[cfg(unix)]
    #[tokio::test]
    async fn claude_context_protocol_reuses_only_completed_generation_and_keeps_new_input() {
        let app=crate::tests::app();let bot=crate::tests::bot(&app.db,"claude-code");
        let mut saved_session=String::new();
        for phase in 0..2 {
            app.db.queue(&bot.id,if phase==0 {"First request"} else {"Followup request"},0).unwrap();
            let run=app.db.claim_bot(&bot.id).unwrap().unwrap();
            let script=r#"import sys,json
def send(v):print(json.dumps(v),flush=True)
r=json.loads(sys.stdin.readline());phase=int(sys.argv[1])
assert r['context_protocol']==1 and r['context_resume']==bool(phase)
assert '# Current Kindred task context' not in r['instructions']
assert r['live_context'].startswith('# Current Kindred task context')
assert r['prompt']==('Followup request' if phase else 'First request')
if phase:assert r['context_session_id']==sys.argv[2]
send({'type':'ready','protocol':1,'provider':r['provider'],'model':r['model'],'reasoning_effort':r['reasoning_effort'],'context_protocol':1,'context_session_id':r['context_session_id']})
send({'type':'assistant','text':'Completed once'})
send({'type':'complete','output':'Completed once','context_checkpoint':{'schema':1,'protocol':1,'session_id':r['context_session_id'],'estimated_tokens':100}})
"#;
            let child=tokio::process::Command::new("python3").args(["-u","-c",script,&phase.to_string(),&saved_session])
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).kill_on_drop(true).spawn().unwrap();
            assert_eq!(run_child_context(&app,&bot,&run,child,true).await.unwrap(),"Completed once");
            saved_session=app.db.0.lock().unwrap().query_row("SELECT session_id FROM harness_contexts WHERE bot_id=?",[&bot.id],|r|r.get(0)).unwrap();
            app.db.finish(&run.id,"completed","Completed once","").unwrap();
            assert!(!app.db.events(&run.id).unwrap().iter().any(|e|e["kind"]=="tool_started"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_missing_checkpoint_is_only_recoverable_before_provider_input() {
        for pre_input in [true,false] {
            let app=crate::tests::app();let bot=crate::tests::bot(&app.db,"claude-code");
            app.db.queue(&bot.id,"Synthetic check",0).unwrap();let run=app.db.claim_bot(&bot.id).unwrap().unwrap();
            let script=r#"import sys,json
r=json.loads(sys.stdin.readline())
print(json.dumps({'type':'error','code':'context_unavailable','context_protocol':1,'context_pre_input':sys.argv[1]=='true'}),flush=True)
"#;
            let child=tokio::process::Command::new("python3").args(["-u","-c",script,if pre_input {"true"} else {"false"}])
                .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).kill_on_drop(true).spawn().unwrap();
            let error=run_child_context(&app,&bot,&run,child,true).await.unwrap_err();
            assert_eq!(error.downcast_ref::<MissingContext>().is_some(),pre_input);
        }
    }
    use super::*;
    #[tokio::test]
    async fn grok_connection_requires_account_binding_before_vm_access() {
        let app = crate::tests::app();
        for mut body in [json!({}), json!({"account_id":"../other"}), json!({"account_id":"work"})] {
            assert!(account(&app, "grok", "login", &mut body).await.is_err());
        }
        // Account actions do not bypass the normal bot runtime to submit inference.
        let mut body = json!({"account_id":uuid::Uuid::new_v4().to_string()});
        assert!(account(&app, "grok", "infer", &mut body).await.is_err());
    }
    #[tokio::test]
    async fn waiting_correction_stops_new_tools_and_is_delivered_once_in_same_session() {
        for provider in ["claude-code","kimi-code"] {
            let app=crate::tests::app();let bot=crate::tests::bot(&app.db,provider);
            app.db.queue(&bot.id,"Old assignment",0).unwrap();let run=app.db.claim_bot(&bot.id).unwrap().unwrap();
            let source=app.db.chat_send(&run.chat_id,"Corrected assignment",&[]).unwrap().remove(0);
            app.db.request_steering(&source,&run.id).unwrap();
            let script=r#"import sys,json
def read():return json.loads(sys.stdin.readline())
def send(v):print(json.dumps(v),flush=True)
s=read();send({'type':'ready','protocol':1,'provider':s['provider'],'model':s['model'],'reasoning_effort':s['reasoning_effort']})
send({'type':'tool_call','id':'stale-action','name':'memory_read','args':{}})
r=read();assert r['result']['failed'] and r['result']['kindred_turn_control']['yield_for_user_message']
assert 'Corrected assignment' not in json.dumps(r)
send({'type':'assistant','text':'Holding here, your next message is landing.'})
send({'type':'turn_complete','input_id':'initial'})
d=read();assert 'Corrected assignment' in d['prompt'] and 'Old assignment' not in d['prompt']
send({'type':'tool_call','id':'current-action','name':'memory_read','args':{}})
r=read();assert 'kindred_turn_control' not in r['result']
send({'type':'assistant','text':'Correction handled'})
send({'type':'turn_complete','input_id':d['offer_id']})
assert read()['finish']
send({'type':'complete','output':'Holding here, your next message is landing.\nCorrection handled'})
"#;
            let child=tokio::process::Command::new("python3").args(["-u","-c",script]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).kill_on_drop(true).spawn().unwrap();
            assert_eq!(run_child(&app,&bot,&run,child).await.unwrap(),"Correction handled");
            assert_eq!(app.db.run(&source).unwrap().status,"steered");
            assert!(!app.db.user_turn_waiting(&run).unwrap());
            let events=app.db.events(&run.id).unwrap();
            assert_eq!(events.iter().filter(|e|e["kind"]=="user_followups").count(),1);
            assert_eq!(events.iter().filter(|e|e["kind"]=="tool_started" && e["body"]["tool"]=="memory_read").count(),1);
            assert_eq!(events.iter().filter(|e|e["kind"]=="user_update_boundary").count(),1);
            // The hand-over line stays out of the chat; the real answer is posted.
            let rows=app.db.chat_messages(&run.chat_id).unwrap();
            assert!(!rows.iter().any(|m|m["text"].as_str().is_some_and(|t|t.contains("landing"))));
            assert!(rows.iter().any(|m|m["text"]=="Correction handled"));
            assert_eq!(events.iter().filter(|e|e["kind"]=="yield_note").count(),1);
        }
    }
    #[tokio::test]
    async fn classification_subscription_turn_boundary_preserves_each_phase() {
        for provider in ["claude-code","kimi-code"] {for first_work in [false,true] {
            let app=crate::tests::app();let bot=crate::tests::bot(&app.db,provider);app.db.queue(&bot.id,"Synthetic original",0).unwrap();let run=app.db.claim_bot(&bot.id).unwrap().unwrap();
            let source=app.db.chat_send(&run.chat_id,"Exact synthetic next request",&[]).unwrap()[0].clone();app.db.request_steering(&source,&run.id).unwrap();
            let script=r#"import sys,json
first_work=sys.argv[1]=='true'
def read():return json.loads(sys.stdin.readline())
def send(v):print(json.dumps(v),flush=True)
def tool(i):
 send({'type':'tool_call','id':i,'name':'set_task_title','args':{'title':'Review actual website'}})
 assert read()['type']=='tool_result'
start=read();send({'type':'ready','protocol':1,'provider':start['provider'],'model':start['model'],'reasoning_effort':start['reasoning_effort']})
if first_work:tool('name-first')
send({'type':'assistant','text':'First opening'})
send({'type':'assistant','text':'First final'})
send({'type':'turn_complete','input_id':'initial'})
decision=read();assert 'Exact synthetic next request' in decision['prompt'] and decision['offer_id']
if not first_work:tool('name-second')
send({'type':'assistant','text':'Second opening'})
send({'type':'assistant','text':'Second final'})
send({'type':'turn_complete','input_id':decision['offer_id']})
assert read()['finish']
send({'type':'complete','output':'First opening\nFirst final\nSecond opening\nSecond final'})
"#;
            let child=tokio::process::Command::new("python3").args(["-u","-c",script,if first_work {"true"}else{"false"}]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).kill_on_drop(true).spawn().unwrap();
            assert_eq!(run_child(&app,&bot,&run,child).await.unwrap(),"Second final");
            let rows=app.db.chat_messages(&run.chat_id).unwrap();let find=|text:&str|rows.iter().find(|m|m["text"]==text).unwrap();
            assert_eq!(find("First opening")["progress"]["work_qualified"],first_work);
            assert_eq!(find("Second opening")["progress"]["work_qualified"],!first_work);
            assert_eq!(find("First final")["progress"]["phase"],"final_answer");assert_eq!(find("Second final")["progress"]["phase"],"final_answer");
            assert_eq!(app.db.run(&source).unwrap().status,"steered");
        }}
    }
    #[test]
    fn long_native_calls_have_a_separate_nonrenewing_deadline() {
        assert_eq!(frame_timeout(false, 600, None), Duration::from_secs(60));
        assert_eq!(frame_timeout(true, 600, None), Duration::from_secs(600));
        assert_eq!(frame_timeout(true, 600, Some(Duration::from_secs(300))), Duration::from_secs(3300));
        assert_eq!(frame_timeout(true, 600, Some(Duration::from_secs(3590))), Duration::from_secs(10));
        assert_eq!(frame_timeout(true, 600, Some(Duration::from_secs(3601))), Duration::ZERO);
    }
    #[tokio::test]
    async fn explicit_claude_usage_limit_stops_before_timeout() {
        let app=crate::tests::app();let bot=crate::tests::bot(&app.db,"claude-code");
        app.db.queue(&bot.id,"Synthetic check",0).unwrap();let run=app.db.claim_bot(&bot.id).unwrap().unwrap();
        let script=r#"import sys,json,time
json.loads(sys.stdin.readline())
print(json.dumps({'type':'assistant','is_error':True,'text':"You've hit your session limit · resets 9:50pm (UTC)"}),flush=True)
time.sleep(30)
"#;
        let child=tokio::process::Command::new("python3").args(["-u","-c",script]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::inherit()).kill_on_drop(true).spawn().unwrap();
        let error=tokio::time::timeout(Duration::from_secs(3),run_child(&app,&bot,&run,child)).await.unwrap().unwrap_err();
        assert_eq!(error.to_string(),CLAUDE_USAGE_LIMIT);
        assert!(!claude_usage_limit("claude-code",&json!({"text":"You've hit your session limit"})));
        assert!(!claude_usage_limit("kimi-code",&json!({"is_error":true,"text":"You've hit your session limit"})));
        assert!(!claude_usage_limit("claude-code",&json!({"is_error":true,"text":"Connection reset"})));
    }
    #[test]
    fn claude_session_expiry_requires_provider_error_provenance() {
        let text = "Failed to authenticate: OAuth session expired and could not be refreshed";
        assert!(expired_claude_session("claude-code", &json!({"is_error":true,"text":text})));
        assert!(!expired_claude_session("claude-code", &json!({"text":text})));
        assert!(!expired_claude_session("kimi-code", &json!({"is_error":true,"text":text})));
        assert!(!expired_claude_session("claude-code", &json!({"is_error":true,"text":"Connection timed out"})));
    }
}
