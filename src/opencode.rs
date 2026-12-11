//! Official OpenCode API-key accounts; Go and Zen never fall back to each other.
use crate::{
    db::{Bot, Run},
    runtime::{App, Shared},
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::{Value, json};
use std::time::Duration;

fn base(id: &str) -> Result<&'static str> {
    match id {
        "opencode" => Ok("https://opencode.ai/zen/v1"),
        "opencode-go" => Ok("https://opencode.ai/zen/go/v1"),
        _ => anyhow::bail!("Unknown OpenCode provider"),
    }
}
fn supported(id: &str) -> Result<Vec<Value>> {
    base(id)?;
    let catalog: Value = serde_json::from_str(include_str!("../harness/pi/opencode-models.json"))?;
    Ok(catalog[id]
        .as_array()
        .context("Missing OpenCode model metadata")?
        .clone())
}
fn client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .user_agent(concat!("Kindred/", env!("CARGO_PKG_VERSION")))
        .build()
}
async fn read_json(mut response: reqwest::Response, limit: usize, name: &str) -> Result<Value> {
    ensure!(
        response.status().is_success(),
        "{name} returned HTTP {}",
        response.status().as_u16()
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(bytes.len() + chunk.len() <= limit, "{name} is too large");
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).with_context(|| format!("Invalid {name} response"))
}
async fn available(id: &str) -> Result<Vec<Value>> {
    let response = client()?
        .get(format!("{}/models", base(id)?))
        .send()
        .await
        .context("Could not load OpenCode models; check the Kindred server connection")?;
    let live = read_json(response, 2 * 1024 * 1024, "OpenCode model catalogue").await?;
    let ids = live["data"]
        .as_array()
        .context("Invalid OpenCode catalogue")?;
    let models = supported(id)?
        .into_iter()
        .filter(|m| ids.iter().any(|v| v["id"] == m["id"]))
        .collect::<Vec<_>>();
    ensure!(
        !models.is_empty(),
        "No OpenCode models match the installed harness. Update Kindred to refresh model support."
    );
    Ok(models)
}
pub async fn save_key(
    State(app): State<Shared>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> Result<Json<Value>, crate::web::Error> {
    base(&id)?;
    let key = body["key"].as_str().context("API key is required")?.trim();
    crate::connections::save_credential(&app, &id, "", key)?;
    Ok(Json(json!({"saved":true,"connected":!key.is_empty()})))
}
pub async fn models(Path(id): Path<String>) -> Result<Json<Value>, crate::web::Error> {
    let data=available(&id).await?.iter().map(|m|json!({"model":m["id"],"displayName":m["name"],"reasoning":m["reasoning"],"vision":m["input"].as_array().is_some_and(|v|v.iter().any(|v|v=="image")),"context_window":m["contextWindow"]})).collect::<Vec<_>>();
    Ok(Json(json!({"data":data})))
}

// Go reports whole percentages used across all clients. Local request totals
// cannot establish the allowance remaining on the subscription.
fn go_windows(data: &Value, now: i64) -> Vec<Value> {
    let mut windows = Vec::new();
    for (key, label, minutes) in [
        ("rolling", "5 hours", Some(300)),
        ("weekly", "Weekly", Some(10080)),
        ("monthly", "Monthly", None),
    ] {
        let meter = &data["usage"][key];
        let used = match (meter["status"].as_str(), meter["percent"].as_u64()) {
            (Some("ok"), Some(value @ 0..=100)) => value,
            (Some("rate-limited"), Some(0..=100)) => 100,
            _ => continue,
        };
        let mut window = json!({"label":label,"used":used,"limit":100});
        if let Some(duration) = minutes {
            window["minutes"] = json!(duration);
        }
        if let Some(reset) = meter["resetsAt"]
            .as_str()
            .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
        {
            if reset.timestamp() <= now {
                continue;
            }
            window["resets_at"] = json!(reset.timestamp());
        }
        windows.push(window);
    }
    windows
}

pub async fn go_usage(State(app): State<Shared>) -> Result<Json<Value>, crate::web::Error> {
    let key = crate::connections::credential(&app, "opencode-go", "")
        .context("Connect OpenCode Go in Settings > Connections first")?;
    let response = client()?
        .get("https://opencode.ai/inference/go/v1/usage")
        .bearer_auth(key)
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .context("Could not load OpenCode Go usage")?;
    let data = read_json(response, 64 * 1024, "OpenCode Go usage").await?;
    let windows = go_windows(&data, crate::db::now());
    Ok(Json(json!({"windows":windows})))
}

pub async fn run(app: &App, bot: &Bot, run: &Run) -> Result<String> {
    let key = crate::connections::credential(app, &bot.provider, "")
        .context("Connect OpenCode in Settings > Connections first")?;
    let m = available(&bot.provider)
        .await?
        .into_iter()
        .find(|m| m["id"] == bot.model)
        .context("Choose an available OpenCode model in bot settings")?;
    let suffix = match m["api"].as_str() {
        Some("anthropic-messages") => "messages",
        Some("openai-responses") => "responses",
        Some("openai-completions") => "chat/completions",
        _ => anyhow::bail!("Unsupported OpenCode model transport"),
    };
    let endpoint = format!("{}/{suffix}", base(&bot.provider)?);
    let info = json!({"id":bot.model,"context_window":m["contextWindow"],"reasoning":m["reasoning"],"vision":m["input"].as_array().is_some_and(|v|v.iter().any(|v|v=="image")),"max_tokens":m["maxTokens"]});
    crate::pi::custom(app, bot, run, &key, info, &endpoint).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_usage_maps_percent_used_and_reset_times_in_window_order() {
        let data = json!({"usage":{
            "monthly":{"status":"ok","percent":0,"resetsAt":"2030-02-01T00:00:00Z"},
            "weekly":{"status":"rate-limited","percent":100,"resetsAt":"2030-01-03T00:00:00Z"},
            "rolling":{"status":"ok","percent":30,"resetsAt":"2030-01-02T07:30:00.000-05:00"}
        }});
        assert_eq!(
            go_windows(&data, 1_893_571_200),
            vec![
                json!({"label":"5 hours","minutes":300,"used":30,"limit":100,"resets_at":1893587400}),
                json!({"label":"Weekly","minutes":10080,"used":100,"limit":100,"resets_at":1893628800}),
                json!({"label":"Monthly","used":0,"limit":100,"resets_at":1896134400}),
            ]
        );
    }

    #[test]
    fn go_usage_skips_missing_invalid_and_expired_meters_independently() {
        assert!(go_windows(&json!({}), 0).is_empty());
        for invalid in [json!(null), json!("0"), json!(-1), json!(101), json!(0.5)] {
            let data = json!({"usage":{
                "rolling":{"status":"ok","percent":invalid},
                "weekly":{"status":"ok","percent":0,"resetsAt":"2030-01-02T08:00:00Z"},
                "monthly":{"status":"rate-limited","percent":99}
            }});
            assert_eq!(
                go_windows(&data, 1_893_571_200),
                vec![json!({"label":"Monthly","used":100,"limit":100})]
            );
        }
    }
}
