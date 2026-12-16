mod waiting_state;
mod tool_catalog;
mod initiative;
mod initiative_followups;
#[cfg(test)]
mod initiative_followup_tests;
#[cfg(test)]
mod initiative_tests;
#[cfg(test)]
mod initiative_integration_tests;
#[cfg(test)]
mod initiative_permission_tests;
mod document_preview;
mod progress_updates;
mod task_presentation;
mod primary_bot;
mod work_rules;
mod artifact_export;
mod chat_edit;
mod artifact_library;
mod attachment_input;
mod attachments;
mod attention;
mod avatars;
mod avatar_profiles;
#[cfg(test)]
mod bot_archive_tests;
mod bot_drafts;
mod bot_archive;
mod bot_instructions;
mod browser_use;
#[cfg(test)]
mod chat_history_tests;
#[cfg(test)]
mod chat_send_tests;
#[cfg(test)]
mod chat_tests;
mod chats;
mod cli_providers;
mod codex_connectors;
mod collaboration;
mod command_jobs;
mod commands;
mod composio;
mod config;
mod connection_routes;
mod connections;
mod connector_artifacts;
mod connector_edits;
mod email_draft_preview;
mod email_links;
mod email_outbox;
mod email_contacts;
mod connector_policy;
mod connector_records;
mod connector_results;
mod continuity;
mod work_state;
mod harness_context;
mod harness_native;
#[cfg(test)]
mod harness_context_tests;
mod memory_maintenance;
mod memory_notes;
#[cfg(test)]
mod continuity_tests;
mod visual_panels;
mod workflow_panels;
mod conversation_updates;
mod db;
mod desktop_sessions;
#[cfg(test)]
mod decision_tests;
mod deliverables;
#[cfg(test)]
mod experience_tests;
mod gmail_push;
mod gmail_accounts;
mod gmail_onboarding;
mod guest;
mod instructions;
mod local_access;
mod mail_watch;
mod slack_watch;
mod mobile_push;
mod managed_process;
mod message_actions;
mod message_search;
#[cfg(test)]
#[path = "../desktop/src/notification_xml.rs"]
mod notification_xml;
mod notifications;
mod opencode;
mod pairing;
mod pi;
mod plans;
mod workspace_artifacts;
#[cfg(test)]
mod plans_tests;
mod profiles;
mod provider_accounts;
mod provider_output_overrides;
mod provider_catalog;
mod provider_inbox;
mod provider_retry;
mod providers;
mod dictation;
mod questions;
mod quiet_output;
#[cfg(test)]
mod recovery_fairness_tests;
#[cfg(test)]
mod recovery_isolation_tests;
mod resources;
mod routine_controls;
mod routine_incidents;
mod routine_completion;
mod routine_recovery;
#[cfg(test)]
mod routine_completion_tests;
#[cfg(test)]
mod quiet_recovery_parent_tests;
#[cfg(test)]
mod routine_duplicate_tests;
mod routine_updates;
mod rpc;
mod run_limits;
mod runtime;
mod schedules;
mod screen_control;
#[cfg(test)]
#[path = "../desktop/src/session_handoff.rs"]
mod session_handoff;
#[cfg(test)]
mod settings_tests;
#[cfg(test)]
#[path = "../desktop/src/skill_files.rs"]
mod skill_files;
mod skill_import;
mod skill_refresh;
mod task_recovery;
mod team_chats;
#[cfg(test)]
mod team_restart_tests;
#[cfg(test)]
mod tests;
mod timezone;
mod uploads;
mod user_tasks;
mod secret_entry;
mod login_vault;
mod sign_in;
mod vm;
mod vm_maintenance;
mod vnc;
mod voice;
mod web;
mod release_github;
mod server_update;
#[cfg(test)]
mod workflow_recovery_tests;
mod workspace_import;
mod workspace_transfer;
mod workspace_migration;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use std::{io::Write, path::PathBuf};

#[derive(Parser)]
#[command(version, about = "AI teammates on your own shared Linux VM")]
struct Cli {
    #[arg(long, default_value = "kindred.toml", global = true)]
    config: PathBuf,
    #[command(subcommand)]
    command: Action,
}
#[derive(Subcommand)]
enum Action {
    /// Write a starter config. Does not provision a VM or change system services.
    Init,
    /// Print a new random server access token.
    Token,
    /// Validate the config without contacting providers or the VM.
    Check,
    /// Start the personal server.
    Serve,
    /// Guest-only JSON stdin/stdout tool bridge. Install this binary inside the bot VM too.
    GuestRpc,
    /// Manage password-reset requests from the trusted server console.
    PasswordReset { #[command(subcommand)] command: PasswordResetAction },
    /// Inspect or confirm the fixed Owner of an existing registry from its trusted host.
    Owner { #[command(subcommand)] command: OwnerAction },
}
#[derive(Subcommand)]
enum PasswordResetAction {
    /// List retained requests without requester tokens or passwords.
    List,
    /// Approve a pending request; its browser must still prove the request token.
    Approve { id: String },
    /// Deny a pending request.
    Deny { id: String },
}
#[derive(Subcommand)]
enum OwnerAction {
    /// Show non-secret account IDs, names and role flags. Does not select an Owner.
    Status,
    /// Explicitly confirm an enabled administrator. Cannot transfer an established Owner.
    Confirm { #[arg(long)] account_id: String, #[arg(long)] confirm_username: String },
}
#[tokio::main]
async fn main() -> Result<()> {
    if managed_process::worker_argument() {
        return Ok(());
    }
    let cli = Cli::parse();
    match cli.command {
        Action::Init => {
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&cli.config)
                .context("config already exists or cannot be created")?;
            f.write_all(toml::to_string_pretty(&config::Config::default())?.as_bytes())?;
            println!(
                "Created {}. Run `kindred token` and set KINDRED_TOKEN before serving.",
                cli.config.display()
            );
        }
        Action::Token => println!(
            "{}{}",
            uuid::Uuid::new_v4().simple(),
            uuid::Uuid::new_v4().simple()
        ),
        Action::Check => {
            config::Config::load(&cli.config)?;
            println!("Configuration is valid. Provider and VM connectivity were not tested.");
        }
        Action::GuestRpc => guest::rpc().await?,
        Action::Owner { command } => {
            let config= config::Config::load(&cli.config).map_err(|_|anyhow::anyhow!("Could not load the selected configuration; check its path and settings"))?;
            let result=match command {OwnerAction::Status=>profiles::host_owner(&config,None)?,OwnerAction::Confirm{account_id,confirm_username}=>profiles::host_owner(&config,Some((&account_id,&confirm_username)))?};
            println!("{}",serde_json::to_string_pretty(&result)?);
        },
        Action::PasswordReset { command } => {
            let config=config::Config::load(&cli.config)
                .map_err(|_|anyhow::anyhow!("Could not load the selected configuration; check its path and settings"))?;
            let result=match command {
                PasswordResetAction::List=>profiles::host_password_resets(&config,None)?,
                PasswordResetAction::Approve { id }=>profiles::host_password_resets(&config,Some((&id,"approve")))?,
                PasswordResetAction::Deny { id }=>profiles::host_password_resets(&config,Some((&id,"deny")))?,
            };
            println!("{}",serde_json::to_string_pretty(&result)?);
        },
        Action::Serve => {
            let config = config::Config::load(&cli.config)?;
            let listen = config.listen;
            let mut listeners = Vec::new();
            for address in std::iter::once(listen).chain(config.additional_listen.iter().copied()) {
                listeners.push(tokio::net::TcpListener::bind(address).await
                    .with_context(|| format!("Could not listen on {address}"))?);
            }
            let legacy = !config.profiles.enabled || config.profiles.import_legacy;
            let app = if legacy {
                let token = std::env::var(&config.token_env)
                    .context("Set KINDRED_TOKEN before serving a legacy workspace")?;
                ensure!(
                    token.len() >= 32,
                    "Server access token must be at least 32 bytes"
                );
                Some(runtime::App::open(config.clone(), token)?)
            } else {
                None
            };
            let scheduler = app
                .as_ref()
                .map(|app| tokio::spawn(runtime::scheduler(app.clone())));
            if let Some(app) = &app {
                tokio::spawn(provider_catalog::startup(app.clone()));
            }
            let router = if config.profiles.enabled {
                profiles::router(profiles::Profiles::open(config.clone(), app, true)?)
            } else {
                web::router(app.unwrap())
            };
            println!(
                "Kindred {} listening at {}",
                env!("CARGO_PKG_VERSION"),
                config.public_url
            );
            let (shutdown, _) = tokio::sync::watch::channel(false);
            let _ = web::SHUTDOWN.set(shutdown.subscribe());
            let mut servers = tokio::task::JoinSet::new();
            for listener in listeners {
                let mut stopped = shutdown.subscribe();
                let service = router.clone().into_make_service_with_connect_info::<std::net::SocketAddr>();
                servers.spawn(async move {
                    axum::serve(listener, service).with_graceful_shutdown(async move {
                        let _ = stopped.changed().await;
                    }).await
                });
            }
            let first = tokio::select! {
                _ = tokio::signal::ctrl_c() => None,
                result = servers.join_next() => result,
            };
            let _ = shutdown.send(true);
            while let Some(result) = servers.join_next().await { result??; }
            if let Some(result) = first { result??; }
            if let Some(scheduler) = scheduler {
                scheduler.abort();
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod screen_capacity_tests;

mod screen_capacity;

#[cfg(test)]
mod skill_maintenance_tests;
