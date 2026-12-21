use crate::{
    PKG_VERSION,
    agent::{
        acp::listing::{format_acp_agents, list_acp_rows},
        agent_loop::AgentLoop,
        context::BOOTSTRAP_FILES,
        skill_operation::SkillOperation,
        skill_proposals::{SkillProposal, SkillProposalStore},
        skill_store::SkillChange,
        skills::SkillSummary,
        subagent::format_subagents_list,
        tools::{
            mcp::{load_mcp_tools_from_config, mcp_presets_api},
            registry::{ToolListExposure, ToolSummary},
            tool_search::tool_summaries_for_view,
        },
    },
    bus::events::OutboundMessage,
    command::{
        CommandContext, CommandHandler, CommandRouter,
        types::{ChatCommand, ProposalTarget, SkillsReviewRequest, SubagentsFilter},
    },
    config::{
        loader::{load_config, resolve_config_env_vars, save_config},
        overlay::overlay_is_active,
        schema::{Config, McpServerConfig},
    },
    security::workspace_access::WorkspaceAccessMode,
    session::goal_state::{self, GoalUpdateAction},
    utils::{
        gitstore::{CommitInfo, GitStore},
        helpers::build_status_content,
        restart::restart_with_notice,
        searchusage::fetch_search_usage,
    },
};
use async_trait::async_trait;
use futures::FutureExt;
use std::str::FromStr;
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    panic::AssertUnwindSafe,
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

/// Build an outbound reply addressed back to the inbound message's channel/chat.
fn reply(ctx: &CommandContext, content: impl Into<String>) -> OutboundMessage {
    OutboundMessage {
        channel: ctx.msg.channel.clone(),
        chat_id: ctx.msg.chat_id.clone(),
        content: content.into(),
        reply_to: None,
        media: vec![],
        metadata: ctx.msg.metadata.clone(),
        event: None,
    }
}

fn reply_as_text(ctx: &CommandContext, content: impl Into<String>) -> OutboundMessage {
    let mut metadata = ctx.msg.metadata.clone();
    metadata.insert("render_as".to_string(), "text".into());
    OutboundMessage {
        channel: ctx.msg.channel.clone(),
        chat_id: ctx.msg.chat_id.clone(),
        content: content.into(),
        reply_to: None,
        media: vec![],
        metadata,
        event: None,
    }
}

fn reply_as_markdown(ctx: &CommandContext, content: impl Into<String>) -> OutboundMessage {
    let mut metadata = ctx.msg.metadata.clone();
    metadata.insert("render_as".to_string(), "markdown".into());
    OutboundMessage {
        channel: ctx.msg.channel.clone(),
        chat_id: ctx.msg.chat_id.clone(),
        content: content.into(),
        reply_to: None,
        media: vec![],
        metadata,
        event: None,
    }
}

fn reply_no_loop(ctx: &CommandContext, command: &str) -> OutboundMessage {
    reply(
        ctx,
        format!("No agent available to execute command: {command}."),
    )
}

fn dream_git_uninitialized_message(last_dream_cursor: u64) -> &'static str {
    if last_dream_cursor == 0 {
        "Dream has not run yet. Run `/dream`, or wait for the next scheduled Dream cycle."
    } else {
        "Dream history is not available because memory versioning is not initialized."
    }
}

struct CmdStop;

/// Cancel all active tasks and subagents for the session.
#[async_trait]
impl CommandHandler for CmdStop {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/stop");
        };
        let total = agent_loop.abort_session(&ctx.msg).await;
        let content = if total > 0 {
            format!("Stopped {total} task(s).")
        } else {
            "No active task to stop.".to_string()
        };
        reply(ctx, content)
    }
}

struct CmdRestart;

/// Restart the process in-place via exec/spawn after a short delay.
#[async_trait]
impl CommandHandler for CmdRestart {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/restart");
        };
        let bus = agent_loop.bus();
        let msg = ctx.msg.clone();
        let channel = msg.channel.clone();
        let chat_id = msg.chat_id.clone();
        // The actual restart is deferred so the "Restarting..." reply can be
        // delivered first. On a successful Unix exec the process is replaced and
        // never returns; only the failure path falls through, so report it via
        // the bus since this task outlives the handler's return value.
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if let Err(e) = restart_with_notice(&channel, &chat_id) {
                log::error!("Failed to restart: {e}");
                let _ = bus.publish_outbound(OutboundMessage {
                    channel,
                    chat_id,
                    content: format!("Failed to restart: {e}"),
                    reply_to: None,
                    media: vec![],
                    metadata: msg.metadata.clone(),
                    event: None,
                });
            }
        });
        reply(ctx, "Restarting...")
    }
}

pub struct CmdNew;

/// Start a fresh session.
#[async_trait]
impl CommandHandler for CmdNew {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/new");
        };
        let (mut session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
        let session_key = session.key.clone();
        let snapshot = session
            .messages
            .get(session.last_consolidated..)
            .map(<[_]>::to_vec);
        if let Err(e) = session_manager.reset_session(session) {
            log::error!("Failed to save session: {e}");
        }
        if let Some(_snapshot) = snapshot {
            // Schedule background
        }
        session_manager.invalidate(&session_key);
        // A fresh session starts from scratch: nothing stays pre-approved.
        drop(session_manager);
        agent_loop.revoke_tool_grants(&ctx.msg.channel, &ctx.msg.chat_id);
        reply(ctx, "New session started.")
    }
}

struct CmdRevoke;

/// What `/revoke` tells the user for what [`AgentLoop::revoke_tool_grants`] answered.
fn revoke_reply(outcome: Option<bool>) -> &'static str {
    match outcome {
        Some(true) => "Tool approvals revoked: every tool call will ask for confirmation again.",
        Some(false) => "Nothing to revoke: no tool calls are pre-approved.",
        None => {
            "Nothing to revoke here: tool confirmation is off, or this chat keeps its approvals \
             on its own screen (the web chat has a Revoke button)."
        }
    }
}

/// Forget the tool calls the user pre-approved ("allow all for this turn/session").
#[async_trait]
impl CommandHandler for CmdRevoke {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/revoke");
        };
        let outcome = agent_loop.revoke_tool_grants(&ctx.msg.channel, &ctx.msg.chat_id);
        reply(ctx, revoke_reply(outcome))
    }
}

struct CmdStatus;

/// Build an outbound status message for a session.
#[async_trait]
impl CommandHandler for CmdStatus {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/status");
        };
        // Scope the `MutexGuard` so it is dropped before `.await` (guard is `!Send`).
        let (session_msg_count, ctx_est) = {
            let (_session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
            let (mut ctx_est, _) = agent_loop
                .consolidator
                .estimate_session_prompt_tokens(&session);
            if ctx_est == 0 {
                ctx_est = agent_loop
                    .last_usage
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .prompt_tokens()
                    .unwrap_or(0) as u64;
            }
            (session.get_history(Some(0)).len(), ctx_est)
        };

        let web_config = agent_loop.web_config.clone();
        let search_config = web_config.search.clone();
        let provider = search_config.provider.as_str();
        let api_key = search_config.api_key.clone();
        let usage = fetch_search_usage(
            provider,
            if api_key.is_empty() {
                None
            } else {
                Some(&api_key)
            },
        )
        .await;
        let search_usage_text = usage.format();
        let mut metadata = ctx.msg.metadata.clone();
        metadata.insert("render_as".to_string(), "text".into());
        let last_usage = *agent_loop
            .last_usage
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let start_time_secs = agent_loop
            .start_time
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();

        let current_model = agent_loop.model();
        OutboundMessage {
            channel: ctx.msg.channel.clone(),
            chat_id: ctx.msg.chat_id.clone(),
            content: build_status_content(
                PKG_VERSION,
                current_model.as_str(),
                start_time_secs,
                &last_usage,
                agent_loop.context_window_tokens(),
                session_msg_count,
                ctx_est,
                Some(search_usage_text.as_str()),
            ),
            reply_to: None,
            media: vec![],
            metadata,
            event: None,
        }
    }
}

struct CmdDream;

/// Manually trigger a Dream consolidation run.
#[async_trait]
impl CommandHandler for CmdDream {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/dream");
        };
        let dream = Arc::clone(&agent_loop.dream);
        let bus = agent_loop.bus();
        let channel = ctx.msg.channel.clone();
        let chat_id = ctx.msg.chat_id.clone();

        tokio::spawn(async move {
            let t0 = Instant::now();
            let content = match AssertUnwindSafe(dream.run()).catch_unwind().await {
                Ok(did_work) => {
                    let elapsed = t0.elapsed().as_secs_f64();
                    if did_work {
                        format!("Dream completed in {:.1}s.", elapsed)
                    } else {
                        "Dream: nothing to process.".to_string()
                    }
                }
                Err(panic) => {
                    let elapsed = t0.elapsed().as_secs_f64();
                    let detail = panic
                        .downcast_ref::<&str>()
                        .map(|s| (*s).to_string())
                        .or_else(|| {
                            panic
                                .downcast_ref::<String>()
                                .map(std::string::ToString::to_string)
                        })
                        .unwrap_or_else(|| "internal error".to_string());
                    format!("Dream failed after {:.1}s: {detail}", elapsed)
                }
            };
            log::info!("Dream: content: {}", content);
            let _ = bus.publish_outbound(OutboundMessage {
                channel,
                chat_id,
                content,
                reply_to: None,
                media: vec![],
                metadata: Default::default(),
                event: None,
            });
        });

        reply(ctx, "Dreaming...")
    }
}

struct CmdHelp;

/// Show available commands.
#[async_trait]
impl CommandHandler for CmdHelp {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        reply(ctx, build_help_text())
    }
}

struct CmdModel;

#[async_trait]
impl CommandHandler for CmdModel {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/model");
        };
        let requested = ctx.args.trim();
        if requested.is_empty() {
            let model = agent_loop.runtime_resolver.get_model();
            return reply_as_text(ctx, format!("Model: {}", model));
        }
        let runtime = agent_loop.set_runtime_model(requested);
        match runtime {
            Ok(runtime) => reply_as_text(ctx, format!("Model: {}", runtime.model)),
            Err(e) => reply_as_text(ctx, format!("Error: {e}")),
        }
    }
}

struct CmdModelPreset;

/// Show or switch the LLM model preset used by this chat session.
///
/// `/model-preset` (no args) reports the session's currently active
/// model/preset. `/model-preset <name>` switches this session (only) to that
/// named preset for future turns; `/model-preset default` clears back to the
/// process-wide default. The switch is session-scoped — it never touches the
/// process-wide default, and other sessions are unaffected.
#[async_trait]
impl CommandHandler for CmdModelPreset {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/model-preset");
        };
        let requested = ctx.args.trim();

        if requested.is_empty() {
            let (_session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
            let runtime = agent_loop.runtime_for_session(Some(&session));
            let provider_name = runtime
                .provider
                .api_base()
                .map(|base| base.to_string())
                .unwrap_or_else(|| "Unknown".to_string());
            return reply_as_text(
                ctx,
                format!(
                    "Model: {} (preset: {})\nProvider base url: {}",
                    runtime.model, runtime.preset_name, provider_name
                ),
            );
        }

        let (mut session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
        let session_key = session.key.clone();
        match agent_loop.set_session_model_preset(&mut session_manager, &session_key, requested) {
            Ok(runtime) => reply_as_text(
                ctx,
                format!(
                    "Model preset set to '{}' for this session (model: {}).",
                    runtime.preset_name, runtime.model
                ),
            ),
            Err(_) => {
                let available = agent_loop.available_model_presets().join(", ");
                reply_as_text(
                    ctx,
                    format!("Unknown model preset '{requested}'. Available presets: {available}"),
                )
            }
        }
    }
}

struct CmdMcpList;

fn format_mcp_list(servers: &[(String, String)]) -> String {
    let mut lines = vec![format!("MCP servers ({} connected):", servers.len())];
    for (name, endpoint) in servers {
        lines.push(format!("- {name} — {endpoint}"));
    }
    lines.join("\n")
}

/// Like [`format_mcp_list`], plus the servers that failed to connect and why.
fn format_mcp_status(servers: &[(String, String)], failed: &[(String, String)]) -> String {
    let mut content = format_mcp_list(servers);
    if !failed.is_empty() {
        content.push_str(&format!("\nFailed to connect ({}):", failed.len()));
        for (name, error) in failed {
            content.push_str(&format!("\n- {name} — {error}"));
        }
    }
    content
}

/// List connected MCP servers and their endpoints, and any that failed to connect.
#[async_trait]
impl CommandHandler for CmdMcpList {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/mcp-list");
        };
        if !agent_loop.is_mcp_configured() {
            return reply_as_text(ctx, "No MCP servers configured.");
        }
        agent_loop.ensure_mcp_connected().await;
        let servers = agent_loop.connected_mcp_endpoints();
        let failed = agent_loop.failed_mcp_servers();
        let content = if servers.is_empty() && failed.is_empty() {
            "No MCP servers connected.".to_string()
        } else {
            format_mcp_status(&servers, &failed)
        };
        reply_as_text(ctx, content)
    }
}

struct CmdMcpPreset;

/// Parse trailing `key=value` tokens (whitespace-separated, first `=` per token)
/// into field-name → value overrides for `/mcp-preset enable`.
fn parse_field_overrides(rest: &str) -> HashMap<String, String> {
    rest.split_whitespace()
        .filter_map(|tok| tok.split_once('='))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .collect()
}

/// Render the preset catalog plus any custom (non-preset) MCP servers already
/// configured, each with its readiness status.
fn format_preset_list(
    presets: &[mcp_presets_api::McpPreset],
    configured: &HashMap<String, McpServerConfig>,
) -> String {
    let known: HashSet<&str> = presets.iter().map(|p| p.name.as_str()).collect();
    let mut lines = vec!["MCP presets:".to_string()];
    for preset in presets {
        let cfg = configured.get(&preset.name);
        let status = mcp_presets_api::status_for(preset, cfg);
        lines.push(format!(
            "- {} ({}) — {}",
            preset.name,
            preset.display_name,
            status.as_str()
        ));
    }
    let mut custom: Vec<&String> = configured
        .keys()
        .filter(|n| !known.contains(n.as_str()))
        .collect();
    custom.sort();
    if !custom.is_empty() {
        lines.push("Custom (non-preset) MCP servers:".to_string());
        for name in custom {
            lines.push(format!("- {name} — configured"));
        }
    }
    lines.join("\n")
}

fn handle_mcp_preset_list(ctx: &CommandContext) -> OutboundMessage {
    let config = load_config(None);
    let presets = match mcp_presets_api::load_mcp_presets(&config.tools.mcp_presets_path) {
        Ok(presets) => presets,
        Err(e) => return reply_as_text(ctx, format!("Error loading MCP presets: {e}")),
    };
    reply_as_text(ctx, format_preset_list(&presets, &config.tools.mcp_servers))
}

/// Commands that rewrite the config file must not run inside a child agent:
/// its config path is the **parent's** file, so a child could give its parent
/// (for example) a new MCP server that the parent then starts.
fn refuse_config_change_in_child(ctx: &CommandContext, in_child: bool) -> Option<OutboundMessage> {
    in_child.then(|| {
        reply_as_text(
            ctx,
            "Error: this agent runs on its parent's configuration and cannot change it.              Change the parent's MCP servers instead.",
        )
    })
}

/// Validate `name`, load the config and preset catalog, and find the preset called
/// `name` (case-insensitive). On failure returns the error text to send back.
fn load_config_and_preset(name: &str) -> Result<(Config, mcp_presets_api::McpPreset), String> {
    if !mcp_presets_api::MCP_PRESET_NAME_RE.is_match(name) {
        return Err(format!("Error: invalid MCP preset name '{name}'."));
    }
    let config = load_config(None);
    let presets = mcp_presets_api::load_mcp_presets(&config.tools.mcp_presets_path)
        .map_err(|e| format!("Error loading MCP presets: {e}"))?;
    presets
        .into_iter()
        .find(|p| p.name.eq_ignore_ascii_case(name))
        .map(|preset| (config, preset))
        .ok_or_else(|| format!("Error: unknown MCP preset '{name}'."))
}

/// Show a preset's details and the fields/variables needed to get it working.
fn handle_mcp_preset_info(ctx: &CommandContext, name: &str) -> OutboundMessage {
    let name = name.trim();
    if name.is_empty() {
        return reply_as_text(ctx, "Usage: /mcp-preset info <name>");
    }
    let (config, preset) = match load_config_and_preset(name) {
        Ok(loaded) => loaded,
        Err(message) => return reply_as_text(ctx, message),
    };
    let configured = config.tools.mcp_servers.get(&preset.name);
    reply_as_text(
        ctx,
        mcp_presets_api::format_preset_details(&preset, configured),
    )
}

fn handle_mcp_preset_enable(ctx: &CommandContext, rest: &str) -> OutboundMessage {
    if let Some(refusal) = refuse_config_change_in_child(ctx, overlay_is_active()) {
        return refusal;
    }
    let (name, field_args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let name = name.trim();
    if name.is_empty() {
        return reply_as_text(ctx, "Usage: /mcp-preset enable <name> [field=value ...]");
    }
    let (mut config, preset) = match load_config_and_preset(name) {
        Ok(loaded) => loaded,
        Err(message) => return reply_as_text(ctx, message),
    };
    let overrides = parse_field_overrides(field_args);
    if let Err(e) =
        mcp_presets_api::enable_preset(&mut config.tools.mcp_servers, &preset, &overrides)
    {
        return reply_as_text(ctx, format!("Error: {e}"));
    }
    if let Err(e) = save_config(&config, None) {
        return reply_as_text(ctx, format!("Error saving config: {e}"));
    }
    reply_as_text(
        ctx,
        format!(
            "Enabled MCP preset '{}'. Restart rust-bot for the change to take effect.",
            preset.display_name
        ),
    )
}

fn handle_mcp_preset_disable(ctx: &CommandContext, name: &str) -> OutboundMessage {
    if let Some(refusal) = refuse_config_change_in_child(ctx, overlay_is_active()) {
        return refusal;
    }
    let name = name.trim();
    if name.is_empty() {
        return reply_as_text(ctx, "Usage: /mcp-preset disable <name>");
    }
    if !mcp_presets_api::MCP_PRESET_NAME_RE.is_match(name) {
        return reply_as_text(ctx, format!("Error: invalid MCP preset name '{name}'."));
    }
    let mut config = load_config(None);
    if !mcp_presets_api::disable_preset(&mut config.tools.mcp_servers, name) {
        return reply_as_text(ctx, format!("'{name}' is not an enabled MCP server."));
    }
    if let Err(e) = save_config(&config, None) {
        return reply_as_text(ctx, format!("Error saving config: {e}"));
    }
    reply_as_text(
        ctx,
        format!("Disabled MCP server '{name}'. Restart rust-bot for the change to take effect."),
    )
}

/// Connect to an already-enabled MCP server right away (no restart needed) and
/// report its tool surface. Resolves `${ENV_VAR}` placeholders the same way a
/// real startup connection would, via [`resolve_config_env_vars`].
async fn handle_mcp_preset_test(ctx: &CommandContext, name: &str) -> OutboundMessage {
    let name = name.trim();
    if name.is_empty() {
        return reply_as_text(ctx, "Usage: /mcp-preset test <name>");
    }
    if !mcp_presets_api::MCP_PRESET_NAME_RE.is_match(name) {
        return reply_as_text(ctx, format!("Error: invalid MCP preset name '{name}'."));
    }
    let config = match resolve_config_env_vars(&load_config(None)) {
        Ok(config) => config,
        Err(e) => return reply_as_text(ctx, format!("Error resolving config env vars: {e}")),
    };
    let Some(server_cfg) = config.tools.mcp_servers.get(name) else {
        return reply_as_text(ctx, format!("'{name}' is not an enabled MCP server."));
    };
    let timeout_secs = server_cfg.tool_timeout.clamp(5, 20);
    match tokio::time::timeout(
        Duration::from_secs(u64::from(timeout_secs)),
        load_mcp_tools_from_config(server_cfg, name),
    )
    .await
    {
        Ok(Ok(loaded)) => {
            let tool_names: Vec<String> = loaded.tools.iter().map(|t| t.name()).collect();
            if tool_names.is_empty() {
                reply_as_text(ctx, format!("'{name}' connected, but reported no tools."))
            } else {
                reply_as_text(
                    ctx,
                    format!(
                        "'{name}' connected with {} tools: {}",
                        tool_names.len(),
                        tool_names.join(", ")
                    ),
                )
            }
        }
        Ok(Err(e)) => reply_as_text(ctx, format!("'{name}' could not connect: {e}")),
        Err(_) => reply_as_text(ctx, format!("'{name}' test timed out.")),
    }
}

/// Manage built-in MCP server presets: list the catalog, enable/disable a preset
/// (persisted to `config.json`; requires a restart to take effect), or test an
/// already-enabled preset's connection immediately.
#[async_trait]
impl CommandHandler for CmdMcpPreset {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        if ctx.agent_loop.is_none() {
            return reply_no_loop(ctx, "/mcp-preset");
        }
        let trimmed = ctx.args.trim();
        let (sub, rest) = match trimmed.split_once(char::is_whitespace) {
            Some((sub, rest)) => (sub, rest.trim()),
            None => (trimmed, ""),
        };
        match sub {
            "list" => handle_mcp_preset_list(ctx),
            "info" | "show" => handle_mcp_preset_info(ctx, rest),
            "enable" => handle_mcp_preset_enable(ctx, rest),
            "disable" => handle_mcp_preset_disable(ctx, rest),
            "test" => handle_mcp_preset_test(ctx, rest).await,
            "" => reply_as_text(
                ctx,
                "Usage: /mcp-preset <list|info|enable|disable|test> [name] [key=value ...]",
            ),
            other => reply_as_text(
                ctx,
                format!(
                    "Unknown /mcp-preset subcommand '{other}'. Use list, info, enable, disable, or test."
                ),
            ),
        }
    }
}

struct CmdDreamLog;

impl CmdDreamLog {
    fn extract_changed_files(diff: &str) -> Vec<String> {
        let mut files = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for line in diff.lines() {
            if !line.starts_with("diff --git ") {
                continue;
            }
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 4 {
                continue;
            }
            let mut path = parts[3].to_string();
            if let Some(stripped) = path.strip_prefix("b/") {
                path = stripped.to_string();
            }
            if seen.insert(path.clone()) {
                files.push(path);
            }
        }
        files
    }

    fn format_changed_files(diff: &str) -> String {
        let files = Self::extract_changed_files(diff);
        if files.is_empty() {
            "No tracked memory or skill files changed.".to_string()
        } else {
            files
                .iter()
                .map(|path| format!("`{path}`"))
                .collect::<Vec<_>>()
                .join(", ")
        }
    }

    fn format_dream_log_content(
        commit: &CommitInfo,
        diff: &str,
        requested_sha: Option<&str>,
    ) -> String {
        let files_line = Self::format_changed_files(diff);
        let intro = if requested_sha.is_none() {
            "Here is the latest change to the memory and skill files."
        } else {
            "Here is the selected change to the memory and skill files."
        };

        let mut lines = vec![
            "## Dream Update".to_string(),
            String::new(),
            intro.to_string(),
            String::new(),
            format!("- Commit: `{}`", commit.sha),
            format!("- Time: {}", commit.timestamp),
            format!("- Changed files: {files_line}"),
        ];

        if !diff.is_empty() {
            lines.push(String::new());
            lines.push(format!(
                "Use `/dream-restore {}` to undo this change.",
                commit.sha
            ));
            lines.push(String::new());
            lines.push("```diff".to_string());
            lines.push(diff.trim_end().to_string());
            lines.push("```".to_string());
        } else {
            lines.push(String::new());
            lines.push(
                "Dream recorded this version, but there is no file diff to display.".to_string(),
            );
        }

        lines.join("\n")
    }
}

/// Show what the last Dream changed.
/// Default: diff of the latest commit (HEAD~1 vs HEAD).
///With /dream-log <sha>: diff of that specific commit.
#[async_trait]
impl CommandHandler for CmdDreamLog {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/dream-log");
        };
        let store = &agent_loop.consolidator.store;
        let git = &store.git;

        if !git.is_initialized() {
            return reply_as_text(
                ctx,
                dream_git_uninitialized_message(store.get_last_dream_cursor()),
            );
        }

        let args = ctx.args.trim();
        let content = if !args.is_empty() {
            let sha = args.split_whitespace().next().unwrap_or("");
            match git.show_commit_diff(sha) {
                Some((commit, diff)) => Self::format_dream_log_content(&commit, &diff, Some(sha)),
                None => format!(
                    "Couldn't find Dream change `{sha}`.\n\n\
                     Use `/dream-restore` to list recent versions, \
                     or `/dream-log` to inspect the latest one."
                ),
            }
        } else {
            let commits = git.log(1);
            match commits.first().and_then(|c| git.show_commit_diff(&c.sha)) {
                Some((commit, diff)) => Self::format_dream_log_content(&commit, &diff, None),
                None => "Dream memory has no saved versions yet.".to_string(),
            }
        };

        reply_as_text(ctx, content)
    }
}

struct CmdDreamRestore;

impl CmdDreamRestore {
    fn format_restore_list(commits: &[CommitInfo]) -> String {
        let mut lines = vec![
            "## Dream Restore".to_string(),
            String::new(),
            "Choose a version of the memory and skill files to restore. Latest first:".to_string(),
            String::new(),
        ];
        for commit in commits {
            let first_line = commit.message.lines().next().unwrap_or("");
            lines.push(format!(
                "- `{}` {} - {first_line}",
                commit.sha, commit.timestamp
            ));
        }
        lines.extend([
            String::new(),
            "Preview a version with `/dream-log <sha>` before restoring it.".to_string(),
            "Restore a version with `/dream-restore <sha>`.".to_string(),
        ]);
        lines.join("\n")
    }

    fn restore_content(git: &GitStore, sha: &str) -> String {
        let result = git.show_commit_diff(sha);
        let changed_files = if let Some((_, diff)) = &result {
            CmdDreamLog::format_changed_files(diff)
        } else {
            "the tracked memory and skill files".to_string()
        };

        match git.revert(sha) {
            Some(new_sha) => format!(
                "Restored the memory and skill files to the state before `{sha}`.\n\n\
                 - New safety commit: `{new_sha}`\n\
                 - Restored files: {changed_files}\n\n\
                 Use `/dream-log {new_sha}` to inspect the restore diff."
            ),
            None => format!(
                "Couldn't restore Dream change `{sha}`.\n\n\
                 It may not exist, or it may be the first saved version with no earlier state to restore."
            ),
        }
    }
}

/// Revert memory to a previous state.
#[async_trait]
impl CommandHandler for CmdDreamRestore {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/dream-restore");
        };
        let store = &agent_loop.consolidator.store;
        let git = &store.git;
        if !git.is_initialized() {
            return reply_as_text(
                ctx,
                dream_git_uninitialized_message(store.get_last_dream_cursor()),
            );
        }

        let args = ctx.args.trim();
        let content = if args.is_empty() {
            let commits = git.log(10);
            if commits.is_empty() {
                "Dream memory has no saved versions to restore yet.".to_string()
            } else {
                Self::format_restore_list(&commits)
            }
        } else {
            let sha = args.split_whitespace().next().unwrap_or("");
            Self::restore_content(git, sha)
        };

        reply_as_text(ctx, content)
    }
}

struct CmdSkillsReview;

/// Longest preview of a proposal in the `/skills-review` list, in characters.
const PROPOSAL_PREVIEW_CHARS: usize = 80;

impl CmdSkillsReview {
    /// The pending proposals, one line each with a short preview.
    fn format_proposal_list(proposals: &[SkillProposal]) -> String {
        if proposals.is_empty() {
            return "No skill proposals are waiting for review.".to_string();
        }
        let mut lines = vec![
            "## Skill Proposals".to_string(),
            String::new(),
            "Dream proposed these skill changes. Oldest first:".to_string(),
            String::new(),
        ];
        for proposal in proposals {
            lines.push(format!(
                "- `{}` {} `{}` - {}",
                proposal.id,
                proposal.operation.label(),
                proposal.operation.skill_name(),
                Self::proposal_preview(proposal)
            ));
        }
        lines.extend([
            String::new(),
            "Show one with `/skills-review <id>`.".to_string(),
            "Accept with `/skills-review accept <id>|all`, reject with \
             `/skills-review reject <id>|all`."
                .to_string(),
        ]);
        lines.join("\n")
    }

    /// One line summing up a proposal: its reason, else the start of the
    /// change, shortened to [`PROPOSAL_PREVIEW_CHARS`].
    fn proposal_preview(proposal: &SkillProposal) -> String {
        let text = match (&proposal.reason, &proposal.operation) {
            (Some(reason), _) => reason.clone(),
            (None, SkillOperation::Create { content, .. })
            | (None, SkillOperation::Rewrite { content, .. }) => content.clone(),
            (None, SkillOperation::Patch { new_string, .. }) => new_string.clone(),
            (None, SkillOperation::WriteFile { file_content, .. }) => file_content.clone(),
            (None, SkillOperation::RemoveFile { file_path, .. }) => file_path.clone(),
            (None, SkillOperation::Delete { name }) => name.clone(),
        };
        let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if one_line.chars().count() <= PROPOSAL_PREVIEW_CHARS {
            return one_line;
        }
        let shortened: String = one_line.chars().take(PROPOSAL_PREVIEW_CHARS).collect();
        format!("{shortened}…")
    }

    /// A proposal in full: where it came from and the exact change.
    fn format_proposal_detail(proposal: &SkillProposal) -> String {
        let mut lines = vec![
            format!("## Skill Proposal `{}`", proposal.id),
            String::new(),
            format!(
                "- Change: {} `{}`",
                proposal.operation.label(),
                proposal.operation.skill_name()
            ),
            format!(
                "- Proposed by: {} at {}",
                proposal.origin, proposal.created_at
            ),
        ];
        if let Some(reason) = &proposal.reason {
            lines.push(format!("- Reason: {reason}"));
        }
        lines.push(String::new());
        lines.push(Self::format_operation_body(&proposal.operation));
        lines.extend([
            String::new(),
            format!(
                "Accept with `/skills-review accept {id}`, reject with \
                 `/skills-review reject {id}`.",
                id = proposal.id
            ),
        ]);
        lines.join("\n")
    }

    /// The change an operation makes: the new text, or a diff for a patch.
    fn format_operation_body(operation: &SkillOperation) -> String {
        match operation {
            SkillOperation::Create { content, .. } | SkillOperation::Rewrite { content, .. } => {
                format!("```markdown\n{}\n```", content.trim_end())
            }
            SkillOperation::Patch {
                old_string,
                new_string,
                replace_all,
                ..
            } => {
                let mut diff: Vec<String> =
                    old_string.lines().map(|line| format!("-{line}")).collect();
                diff.extend(new_string.lines().map(|line| format!("+{line}")));
                let scope = if *replace_all {
                    "every occurrence"
                } else {
                    "one occurrence"
                };
                format!("Replaces {scope}:\n```diff\n{}\n```", diff.join("\n"))
            }
            SkillOperation::WriteFile {
                file_path,
                file_content,
                ..
            } => format!(
                "Writes `{file_path}`:\n```\n{}\n```",
                file_content.trim_end()
            ),
            SkillOperation::RemoveFile { file_path, .. } => format!("Removes `{file_path}`."),
            SkillOperation::Delete { name } => format!("Deletes the skill `{name}`."),
        }
    }

    /// The outcome of accepting proposals, with the commit recording them.
    fn format_accept_results(
        results: &[(String, Result<SkillChange, String>)],
        commit_sha: Option<&str>,
    ) -> String {
        let mut lines = vec!["## Skill Proposals Accepted".to_string(), String::new()];
        for (id, result) in results {
            lines.push(match result {
                Ok(change) => format!("- `{id}`: {}", change.message),
                Err(error) => format!("- `{id}`: not applied. {error}"),
            });
        }
        if let Some(sha) = commit_sha {
            lines.extend([
                String::new(),
                format!("Committed as `{sha}`; undo with `/dream-restore {sha}`."),
            ]);
        }
        lines.join("\n")
    }

    /// The outcome of rejecting proposals.
    fn format_reject_results(results: &[(String, Result<SkillProposal, String>)]) -> String {
        let mut lines = vec!["## Skill Proposals Rejected".to_string(), String::new()];
        for (id, result) in results {
            lines.push(match result {
                Ok(proposal) => format!(
                    "- `{id}`: dropped {} `{}`.",
                    proposal.operation.label(),
                    proposal.operation.skill_name()
                ),
                Err(error) => format!("- `{id}`: {error}"),
            });
        }
        lines.join("\n")
    }

    /// The ids `target` names: one, or every pending proposal.
    fn target_ids(proposals: &SkillProposalStore, target: &ProposalTarget) -> Vec<String> {
        match target {
            ProposalTarget::One(id) => vec![id.clone()],
            ProposalTarget::All => proposals
                .list()
                .into_iter()
                .map(|proposal| proposal.id)
                .collect(),
        }
    }

    /// Accept the targeted proposals and commit the skills they changed.
    fn accept(proposals: &SkillProposalStore, git: &GitStore, target: &ProposalTarget) -> String {
        let ids = Self::target_ids(proposals, target);
        if ids.is_empty() {
            return "No skill proposals are waiting for review.".to_string();
        }
        let results: Vec<(String, Result<SkillChange, String>)> = ids
            .into_iter()
            .map(|id| {
                let result = proposals.accept(&id);
                (id, result)
            })
            .collect();
        let accepted_ids: Vec<&str> = results
            .iter()
            .filter(|(_, result)| result.is_ok())
            .map(|(id, _)| id.as_str())
            .collect();
        let commit_sha = if accepted_ids.is_empty() {
            None
        } else {
            git.auto_commit(&format!("skills: accept {}", accepted_ids.join(", ")))
        };
        Self::format_accept_results(&results, commit_sha.as_deref())
    }

    /// Reject the targeted proposals.
    fn reject(proposals: &SkillProposalStore, target: &ProposalTarget) -> String {
        let ids = Self::target_ids(proposals, target);
        if ids.is_empty() {
            return "No skill proposals are waiting for review.".to_string();
        }
        let results: Vec<(String, Result<SkillProposal, String>)> = ids
            .into_iter()
            .map(|id| {
                let result = proposals.reject(&id);
                (id, result)
            })
            .collect();
        Self::format_reject_results(&results)
    }
}

/// Review the skill changes Dream staged (`tools.skills.requireApproval`).
///
/// `/skills-review` lists them, `/skills-review <id>` shows one,
/// `/skills-review accept|reject <id>|all` applies or drops them. Accepting
/// commits the changed skills to the memory git store.
#[async_trait]
impl CommandHandler for CmdSkillsReview {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/skills-review");
        };
        let proposals = agent_loop.dream.skill_proposals();
        let content = match SkillsReviewRequest::parse(&ctx.args) {
            Err(usage) => usage.to_string(),
            Ok(SkillsReviewRequest::List) => Self::format_proposal_list(&proposals.list()),
            Ok(SkillsReviewRequest::Show(id)) => match proposals.get(&id) {
                Ok(proposal) => Self::format_proposal_detail(&proposal),
                Err(error) => error,
            },
            Ok(SkillsReviewRequest::Accept(target)) => {
                Self::accept(proposals, &agent_loop.consolidator.store.git, &target)
            }
            Ok(SkillsReviewRequest::Reject(target)) => Self::reject(proposals, &target),
        };
        reply_as_text(ctx, content)
    }
}

struct CmdMode;

/// Show or switch the agent composition mode used by this chat session.
///
/// `/mode` (no args) reports the effective mode. `/mode standard|minimal|no_mcp`
/// persists an override for this session only. `/mode default` clears it.
#[async_trait]
impl CommandHandler for CmdMode {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/mode");
        };
        let requested = ctx.args.trim();

        if requested.is_empty() {
            let (_session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
            let mode = agent_loop.mode_for_session(Some(&session));
            let source = if session
                .metadata
                .get(crate::session::SESSION_AGENT_MODE_METADATA_KEY)
                .and_then(|v| v.as_str())
                .and_then(crate::agent::modes::AgentMode::parse)
                .is_some()
            {
                "session override"
            } else {
                "process default"
            };
            return reply_as_text(ctx, format!("Agent mode: {} ({source})", mode.as_str()));
        }

        let (mut session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
        let session_key = session.key.clone();
        match agent_loop.set_session_mode(&mut session_manager, &session_key, requested) {
            Ok(mode) if requested.eq_ignore_ascii_case("default") => reply_as_text(
                ctx,
                format!(
                    "Agent mode override cleared; using the process default ({}).",
                    mode.as_str()
                ),
            ),
            Ok(mode) => reply_as_text(
                ctx,
                format!("Agent mode set to '{}' for this session.", mode.as_str()),
            ),
            Err(e) => reply_as_text(ctx, e),
        }
    }
}

struct CmdSkills;

/// List the installed skills; each runs by typing `/<name> [args]`.
#[async_trait]
impl CommandHandler for CmdSkills {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/skills");
        };
        let summaries = agent_loop.skills_loader().list_skill_summaries();
        reply_as_markdown(ctx, format_skill_list(&summaries))
    }
}

/// The `/skills` reply: one line per skill with the first line of its
/// description, and how to run one. Skills named like a builtin command are
/// marked, since the builtin wins when typed.
fn format_skill_list(summaries: &[SkillSummary]) -> String {
    if summaries.is_empty() {
        return "No skills installed.".to_string();
    }
    let lines: Vec<String> = summaries
        .iter()
        .map(|summary| {
            let first_line = summary.description.lines().next().unwrap_or("").trim();
            let shadowed = if ChatCommand::from_str(&summary.name.to_lowercase()).is_ok() {
                " _(shadowed by the builtin command of the same name)_"
            } else {
                ""
            };
            format!("- **/{}** — {first_line}{shadowed}", summary.name)
        })
        .collect();
    format!(
        "Skills ({} installed). Run one with `/<name> [arguments]`:\n{}",
        lines.len(),
        lines.join("\n")
    )
}

struct CmdTools;

#[async_trait]
impl CommandHandler for CmdTools {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/tools");
        };
        let (_session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
        let registry = agent_loop.tools_for_session(Some(&session));
        let content = format_tool_list(&tool_summaries_for_view(&registry));
        // Raw markdown: the web UI renders it natively and the CLI styles it itself.
        // Pre-rendering to ANSI here leaks escape codes into non-terminal channels.
        reply_as_markdown(ctx, content)
    }
}

/// The `/tools` reply: the tools the model can call now (loaded deferred tools marked),
/// then the deferred tools `tool_search` can load, with the first line of their
/// description only, since a deferred MCP server may have many.
fn format_tool_list(summaries: &[ToolSummary]) -> String {
    if summaries.is_empty() {
        return "No tools registered.".to_string();
    }
    let (callable, on_demand): (Vec<&ToolSummary>, Vec<&ToolSummary>) = summaries
        .iter()
        .partition(|summary| summary.exposure.is_callable());
    let callable_lines: Vec<String> = callable
        .iter()
        .map(|summary| {
            let loaded = if summary.exposure == ToolListExposure::Loaded {
                " _(loaded)_"
            } else {
                ""
            };
            format!("- **{}** — {}{loaded}", summary.name, summary.description)
        })
        .collect();
    let mut content = format!(
        "Tools ({} available):\n{}",
        callable_lines.len(),
        callable_lines.join("\n")
    );
    if !on_demand.is_empty() {
        let on_demand_lines: Vec<String> = on_demand
            .iter()
            .map(|summary| {
                let first_line = summary.description.trim().lines().next().unwrap_or("");
                format!("- **{}** — {first_line}", summary.name)
            })
            .collect();
        content.push_str(&format!(
            "\n\nAvailable on demand ({}, loaded with tool_search):\n{}",
            on_demand_lines.len(),
            on_demand_lines.join("\n")
        ));
    }
    content
}

struct CmdWorkspace;

/// Show or switch the workspace scope (project directory + access mode)
/// used by filesystem/shell tools during this chat session.
///
/// `/workspace` (no args) reports the session's currently effective scope.
/// `/workspace <path> [restricted|full]` switches this session (only) to
/// that project directory for future turns (`restricted` is the default
/// access mode when omitted). `/workspace default` clears back to the
/// process-wide default. The switch is session-scoped — it never touches
/// the process-wide default, and other sessions are unaffected.
#[async_trait]
impl CommandHandler for CmdWorkspace {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/workspace");
        };
        let requested = ctx.args.trim();

        if requested.is_empty() {
            let (_session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
            let scope = agent_loop.workspace_scope_for_session(Some(&session));
            return reply_as_text(
                ctx,
                format!(
                    "Workspace: {} (access: {})",
                    scope.project_path.display(),
                    scope.access_mode.as_str()
                ),
            );
        }

        if requested.eq_ignore_ascii_case("default") {
            let (mut session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
            AgentLoop::clear_session_workspace_scope(&mut session_manager, &session.key);
            return reply_as_text(
                ctx,
                "Workspace override cleared; using the process default.",
            );
        }

        let mut parts = requested.splitn(2, char::is_whitespace);
        let path_arg = parts.next().unwrap_or("");
        let mode_arg = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("restricted");
        let access_mode = match mode_arg.parse::<WorkspaceAccessMode>() {
            Ok(mode) => mode,
            Err(e) => return reply_as_text(ctx, format!("Error: {e}")),
        };

        let (mut session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
        let project_path = PathBuf::from(path_arg);
        if !project_path.exists() {
            let create_result = std::fs::create_dir_all(&project_path);
            if let Err(e) = create_result {
                return reply_as_text(ctx, format!("Error creating workspace directory: {e}"));
            }
        }
        match agent_loop.set_session_workspace_scope(
            &mut session_manager,
            &session.key,
            &project_path,
            access_mode,
        ) {
            Ok(scope) => reply_as_text(
                ctx,
                format!(
                    "Workspace set to {} ({}) for this session.",
                    scope.project_path.display(),
                    scope.access_mode.as_str()
                ),
            ),
            Err(e) => reply_as_text(ctx, format!("Error: {e}")),
        }
    }
}

struct CmdGoal;

/// Start, check, or cancel a sustained goal — an objective the agent tracks
/// across many turns (persisted in session metadata, echoed back into the
/// model's own prompt context every turn; see `session::goal_state`).
///
/// `/goal <objective>` starts a new goal for this session immediately (this
/// executes directly rather than nanobot's tag-and-let-the-model-decide
/// design — see the port plan). `/goal` with no args reports the active
/// goal's status, if any. `/goal cancel` (or `/goal clear`) force-clears an
/// active goal — the manual escape hatch for when the model never calls its
/// own `update_goal` tool. The model can also complete/cancel/block/replace
/// the goal itself via that tool during later turns.
#[async_trait]
impl CommandHandler for CmdGoal {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/goal");
        };
        let requested = ctx.args.trim();

        if requested.is_empty() {
            let (_session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
            if !goal_state::sustained_goal_active(&session.metadata) {
                return reply_as_text(
                    ctx,
                    "Usage: /goal <long-running task description> (or /goal cancel to clear an active goal)",
                );
            }
            let objective = session
                .metadata
                .get(goal_state::GOAL_STATE_KEY)
                .and_then(|g| g.get("objective"))
                .and_then(|v| v.as_str())
                .unwrap_or("(no objective text stored)");
            return reply_as_text(ctx, format!("Goal (active): {objective}"));
        }

        if requested.eq_ignore_ascii_case("cancel") || requested.eq_ignore_ascii_case("clear") {
            let (mut session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
            return match agent_loop.update_session_goal(
                &mut session_manager,
                &session.key,
                GoalUpdateAction::Cancel,
                Some("Cancelled via /goal cancel"),
                None,
                None,
            ) {
                Ok(message) => reply_as_text(ctx, message),
                Err(e) => reply_as_text(ctx, format!("Error: {e}")),
            };
        }

        let (mut session_manager, session) = ctx.lock_session_manager_and_session(agent_loop);
        match agent_loop.create_session_goal(&mut session_manager, &session.key, requested, None) {
            Ok(()) => reply_as_text(ctx, format!("Goal started: {requested}")),
            Err(e) => reply_as_text(ctx, format!("Error: {e}")),
        }
    }
}

struct CmdCleanup;

/// Workspace subtrees that must never be touched by `/cleanup`.
const CLEANUP_EXCLUDED_DIRS: &[&str] = &[
    "skills",
    "memory",
    "credentials",
    "sessions",
    "cron",
    ".git",
];

/// Individual files to preserve anywhere in the workspace tree.
const CLEANUP_EXCLUDED_FILES: &[&str] = &["HEARTBEAT.md", ".gitignore"];

impl CmdCleanup {
    fn path_has_excluded_dir(path: &Path, workspace: &Path) -> bool {
        let Ok(rel) = path.strip_prefix(workspace) else {
            return true;
        };
        rel.components().any(|component| {
            if let std::path::Component::Normal(name) = component {
                CLEANUP_EXCLUDED_DIRS
                    .iter()
                    .any(|excluded| name.eq_ignore_ascii_case(excluded))
            } else {
                false
            }
        })
    }

    fn is_protected_file(path: &Path) -> bool {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            return true;
        };
        BOOTSTRAP_FILES
            .iter()
            .any(|file| name.eq_ignore_ascii_case(file))
            || CLEANUP_EXCLUDED_FILES
                .iter()
                .any(|file| name.eq_ignore_ascii_case(file))
    }

    fn list_cleanable_files(dir: &Path, workspace: &Path) -> io::Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        for entry in fs::read_dir(dir)? {
            let path = entry?.path();
            if Self::path_has_excluded_dir(&path, workspace) {
                continue;
            }
            if path.is_dir() {
                files.extend(Self::list_cleanable_files(&path, workspace)?);
            } else if !Self::is_protected_file(&path) {
                files.push(path);
            }
        }
        Ok(files)
    }
}

#[async_trait]
impl CommandHandler for CmdCleanup {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/cleanup");
        };
        let workspace = agent_loop.consolidator.store.workspace.clone();
        let files = match CmdCleanup::list_cleanable_files(&workspace, &workspace) {
            Ok(files) => files,
            Err(err) => {
                return reply_as_text(
                    ctx,
                    format!("Cleanup failed while scanning workspace: {err}"),
                );
            }
        };
        let mut removed_count = 0;
        for file in files {
            log::info!("Cleanup removing {}", file.display());
            if fs::remove_file(&file).is_ok() {
                removed_count += 1;
            }
        }
        reply_as_text(ctx, format!("Cleaned up {} files.", removed_count))
    }
}

struct CmdListSessions;

#[async_trait]
impl CommandHandler for CmdListSessions {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/list-sessions");
        };
        let session_manager = agent_loop
            .session_manager
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let sessions = session_manager.list_sessions();
        let content =
            crate::session::manager::format_sessions_list(&sessions, Some(ctx.key.as_str()));
        reply_as_text(ctx, content)
    }
}

/// `/subagents [spawn|acp|all]`: the spawn tasks of every session in this
/// process and the durable ACP child agents.
struct CmdSubagents;

impl CmdSubagents {
    /// The "Spawn tasks" section; rows of the asking session are marked.
    fn spawn_section(agent_loop: &AgentLoop, ctx: &CommandContext) -> String {
        format_subagents_list(&agent_loop.subagents.list(), Some(ctx.key.as_str()))
    }

    /// The "Child agents" section, or a note when ACP is switched off here.
    fn acp_section(agent_loop: &AgentLoop) -> String {
        let Some(acp_tools) = agent_loop.acp_tools() else {
            return "Child agents are unavailable: ACP is disabled.".to_string();
        };
        let manager = acp_tools.manager();
        let rows = list_acp_rows(manager.store(), manager.index(), |name| {
            manager.is_busy(name)
        });
        format_acp_agents(&rows)
    }
}

#[async_trait]
impl CommandHandler for CmdSubagents {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let filter = match SubagentsFilter::parse(&ctx.args) {
            Ok(filter) => filter,
            Err(usage) => return reply_as_text(ctx, usage),
        };
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/subagents");
        };
        let sections = match filter {
            SubagentsFilter::Spawn => vec![Self::spawn_section(agent_loop, ctx)],
            SubagentsFilter::Acp => vec![Self::acp_section(agent_loop)],
            SubagentsFilter::All => vec![
                Self::spawn_section(agent_loop, ctx),
                Self::acp_section(agent_loop),
            ],
        };
        reply_as_text(ctx, sections.join("\n\n"))
    }
}

struct CmdExamplePrompts;

#[async_trait]
impl CommandHandler for CmdExamplePrompts {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/example-prompts");
        };
        let config = agent_loop.config.clone();
        let prompts = config.example_prompts.join("\n");
        reply_as_text(ctx, format!("Example prompts:\n{}", prompts))
    }
}

struct CmdModelPresets;

#[async_trait]
impl CommandHandler for CmdModelPresets {
    async fn handle(&self, ctx: &CommandContext) -> OutboundMessage {
        let Some(agent_loop) = &ctx.agent_loop else {
            return reply_no_loop(ctx, "/model-presets");
        };
        let config = agent_loop.config.clone();
        let presets = config.model_presets.clone();
        let content = format!(
            "Model presets:\n{}",
            presets
                .iter()
                .map(|(name, preset)| format!("* **{name}** — {preset:?}"))
                .collect::<Vec<String>>()
                .join("\n")
        );
        reply_as_markdown(ctx, &content)
    }
}

/// Build canonical help text shared across channels.
fn build_help_text() -> String {
    let lines: Vec<&str> = vec![
        "🦀 rust-bot commands:",
        "/new — Start a new conversation",
        "/stop — Stop the current task",
        "/restart — Restart the bot",
        "/status — Show bot status",
        "/model — Show the current model",
        "/model-preset — Show the current preset's model and provider or switch to a different preset",
        "/model-presets — List available model presets",
        "/mode — Show this session's agent mode, or switch it: /mode standard|minimal|no_mcp, /mode default to clear",
        "/dream — Manually trigger Dream consolidation",
        "/dream-log — Show what the last Dream changed",
        "/dream-restore — Revert memory and skills to a previous state",
        "/skills-review — Review skill changes Dream proposed: /skills-review <id>, /skills-review accept|reject <id>|all",
        "/skills — List installed skills; run one by typing /<skill-name> [arguments]",
        "/help — Show available commands",
        "/mcp-list — List available MCP servers",
        "/mcp-preset <list|info|enable|disable|test> [name] [key=value ...] — Manage MCP server presets (e.g. github, playwright); info shows the fields a preset needs; enable/disable require a restart to take effect",
        "/tools — List available tools",
        "/revoke — Forget the tool calls you pre-approved (\"allow all for this turn/session\") so every call asks again",
        "/workspace — Show the session's workspace scope, or switch it: /workspace <path> [restricted|full], /workspace default to clear",
        "/goal <task> — Start a sustained goal for this session; /goal to check status, /goal cancel to clear it",
        "/cleanup — Remove stray files from the workspace (keeps memory, sessions, skills, etc.)",
        "/list-sessions — List available sessions in current workspace",
        "/example-prompts — List example prompts",
        "/subagents [spawn|acp|all] — List spawn tasks (id, status, task, session, spawn time) and ACP child agents",
    ];
    lines
        .iter()
        .map(|l| {
            if l.starts_with('/') {
                format!("- {}", l)
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<String>>()
        .join("\n")
}

pub fn register_builtin_commands(router: &mut CommandRouter) {
    router.priority(ChatCommand::Stop.to_string(), Arc::new(CmdStop));
    router.priority(ChatCommand::Restart.to_string(), Arc::new(CmdRestart));
    router.priority(ChatCommand::Status.to_string(), Arc::new(CmdStatus));
    router.exact(ChatCommand::New.to_string(), Arc::new(CmdNew));
    router.exact(ChatCommand::Dream.to_string(), Arc::new(CmdDream));
    router.exact(ChatCommand::DreamLog.to_string(), Arc::new(CmdDreamLog));
    router.exact(
        ChatCommand::DreamRestore.to_string(),
        Arc::new(CmdDreamRestore),
    );
    // `exact` only matches the bare command; the trailing-space `prefix`
    // carries the sha argument.
    router.prefix(format!("{} ", ChatCommand::DreamLog), Arc::new(CmdDreamLog));
    router.prefix(
        format!("{} ", ChatCommand::DreamRestore),
        Arc::new(CmdDreamRestore),
    );
    router.exact(
        ChatCommand::SkillsReview.to_string(),
        Arc::new(CmdSkillsReview),
    );
    router.prefix(
        format!("{} ", ChatCommand::SkillsReview),
        Arc::new(CmdSkillsReview),
    );
    router.exact(ChatCommand::Help.to_string(), Arc::new(CmdHelp));
    router.prefix(ChatCommand::Model.to_string(), Arc::new(CmdModel));
    router.prefix(
        ChatCommand::ModelPreset.to_string(),
        Arc::new(CmdModelPreset),
    );
    router.exact(
        ChatCommand::ModelPresets.to_string(),
        Arc::new(CmdModelPresets),
    );
    router.exact(ChatCommand::McpList.to_string(), Arc::new(CmdMcpList));
    router.prefix(ChatCommand::McpPreset.to_string(), Arc::new(CmdMcpPreset));
    router.exact(ChatCommand::Skills.to_string(), Arc::new(CmdSkills));
    router.exact(ChatCommand::Tools.to_string(), Arc::new(CmdTools));
    router.exact(ChatCommand::Revoke.to_string(), Arc::new(CmdRevoke));
    router.prefix(ChatCommand::Workspace.to_string(), Arc::new(CmdWorkspace));
    router.prefix(ChatCommand::Mode.to_string(), Arc::new(CmdMode));
    router.prefix(ChatCommand::Goal.to_string(), Arc::new(CmdGoal));
    router.exact(ChatCommand::Cleanup.to_string(), Arc::new(CmdCleanup));
    router.exact(
        ChatCommand::ListSessions.to_string(),
        Arc::new(CmdListSessions),
    );
    router.exact(
        ChatCommand::ExamplePrompts.to_string(),
        Arc::new(CmdExamplePrompts),
    );
    // `exact` only matches the bare command; the trailing-space `prefix` carries
    // the filter argument and keeps `/subagentsfoo` out of this handler.
    router.exact(ChatCommand::Subagents.to_string(), Arc::new(CmdSubagents));
    router.prefix(
        format!("{} ", ChatCommand::Subagents),
        Arc::new(CmdSubagents),
    );
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;
    use crate::agent::skill_store::{SkillLimits, SkillStore};
    use crate::bus::events::InboundMessage;
    use chrono::Utc;

    fn summary(name: &str, description: &str, exposure: ToolListExposure) -> ToolSummary {
        ToolSummary {
            name: name.to_string(),
            description: description.to_string(),
            exposure,
        }
    }

    #[test]
    fn format_skill_list_shows_first_description_line_and_usage() {
        let content = format_skill_list(&[
            SkillSummary {
                name: "tdd".into(),
                description: "Test-driven development.\nMore detail.".into(),
            },
            SkillSummary {
                name: "help".into(),
                description: "Shadowed.".into(),
            },
        ]);
        assert!(content.contains("Skills (2 installed)"));
        assert!(content.contains("- **/tdd** — Test-driven development."));
        assert!(!content.contains("More detail."));
        assert!(content.contains("- **/help** — Shadowed. _(shadowed by the builtin"));
    }

    #[test]
    fn format_skill_list_reports_when_there_are_no_skills() {
        assert_eq!(format_skill_list(&[]), "No skills installed.");
    }

    #[test]
    fn format_tool_list_separates_callable_and_on_demand_tools() {
        let content = format_tool_list(&[
            summary(
                "mcp_cms_get_new",
                "Get one entry.\nDetails.",
                ToolListExposure::Deferred,
            ),
            summary(
                "mcp_cms_list_new",
                "List entries.",
                ToolListExposure::Loaded,
            ),
            summary("read_file", "Read a file.", ToolListExposure::Direct),
        ]);

        assert_eq!(
            content,
            "Tools (2 available):\n\
             - **mcp_cms_list_new** — List entries. _(loaded)_\n\
             - **read_file** — Read a file.\n\
             \n\
             Available on demand (1, loaded with tool_search):\n\
             - **mcp_cms_get_new** — Get one entry."
        );
    }

    #[test]
    fn format_tool_list_without_deferred_tools_has_no_on_demand_section() {
        let content = format_tool_list(&[summary(
            "read_file",
            "Read a file.",
            ToolListExposure::Direct,
        )]);
        assert_eq!(
            content,
            "Tools (1 available):\n- **read_file** — Read a file."
        );
    }

    #[test]
    fn format_tool_list_contains_no_ansi_escape_codes() {
        let content = format_tool_list(&[
            summary("read_file", "Read a file.", ToolListExposure::Direct),
            summary(
                "mcp_cms_get_new",
                "Get one entry.",
                ToolListExposure::Deferred,
            ),
        ]);
        assert!(!content.contains('\x1b'), "ANSI escape in: {content:?}");
    }

    #[test]
    fn format_tool_list_with_no_tools() {
        assert_eq!(format_tool_list(&[]), "No tools registered.");
    }

    fn stop_ctx(agent_loop: Option<Arc<crate::agent::agent_loop::AgentLoop>>) -> CommandContext {
        CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: "/stop".into(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            "stop",
            "/stop",
            "",
            agent_loop,
        )
    }

    #[test]
    fn config_changes_are_refused_in_a_child_and_allowed_elsewhere() {
        let ctx = stop_ctx(None);
        let refusal = refuse_config_change_in_child(&ctx, true).expect("a child must be refused");
        assert!(
            refusal.content.contains("cannot change it"),
            "{}",
            refusal.content
        );
        assert!(refuse_config_change_in_child(&ctx, false).is_none());
    }

    #[tokio::test]
    async fn handle_without_agent_loop_reports_no_agent() {
        let out = CmdStop.handle(&stop_ctx(None)).await;
        assert_eq!(out.content, "No agent available to execute command: /stop.");
    }

    #[tokio::test]
    async fn dream_without_agent_loop_reports_no_agent() {
        let ctx = CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: "/dream".into(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            "dream",
            "/dream",
            "",
            None,
        );
        let out = CmdDream.handle(&ctx).await;
        assert_eq!(
            out.content,
            "No agent available to execute command: /dream."
        );
    }

    #[tokio::test]
    async fn model_command_reports_current_model() {
        use crate::providers::base::{GenerationSettings, LLMProviderDyn, LLMResponse};

        struct TestProvider;
        #[async_trait]
        impl LLMProviderDyn for TestProvider {
            fn api_key(&self) -> Option<String> {
                None
            }
            fn api_base(&self) -> Option<String> {
                None
            }
            fn extra_headers(&self) -> Option<HashMap<String, String>> {
                None
            }
            fn generation_settings(&self) -> &GenerationSettings {
                static SETTINGS: std::sync::OnceLock<GenerationSettings> =
                    std::sync::OnceLock::new();
                SETTINGS.get_or_init(GenerationSettings::new)
            }
            fn generation_settings_mut(&mut self) -> &mut GenerationSettings {
                unimplemented!()
            }
            fn spec(&self) -> Option<&crate::providers::registry::ProviderSpec> {
                None
            }
            fn get_default_model(&self) -> String {
                "test".into()
            }
            async fn chat(
                &self,
                _: Vec<serde_json::Value>,
                _: Option<Vec<serde_json::Value>>,
                _: Option<String>,
                _: usize,
                _: Option<f32>,
                _: Option<String>,
                _: Option<serde_json::Value>,
            ) -> LLMResponse {
                LLMResponse::new()
            }
            async fn safe_chat(
                &self,
                _: Vec<serde_json::Value>,
                _: Option<Vec<serde_json::Value>>,
                _: Option<String>,
                _: usize,
                _: Option<f32>,
                _: Option<String>,
                _: Option<serde_json::Value>,
            ) -> LLMResponse {
                LLMResponse::new()
            }
            async fn chat_with_retry(
                &self,
                _: Vec<serde_json::Value>,
                _: Option<Vec<serde_json::Value>>,
                _: Option<String>,
                _: Option<usize>,
                _: Option<f32>,
                _: Option<String>,
                _: Option<serde_json::Value>,
            ) -> LLMResponse {
                LLMResponse::new()
            }
            async fn chat_stream_with_retry_boxed(
                &self,
                _: Vec<serde_json::Value>,
                _: Option<Vec<serde_json::Value>>,
                _: Option<String>,
                _: Option<usize>,
                _: Option<f32>,
                _: Option<String>,
                _: Option<serde_json::Value>,
                _: Option<crate::providers::base::BoxedStreamCallback>,
                _: Option<crate::providers::base::BoxedProgressCallback>,
            ) -> LLMResponse {
                LLMResponse::new()
            }
        }

        let bus = Arc::new(crate::bus::queue::MessageBus::new());
        let provider: Arc<dyn LLMProviderDyn> = Arc::new(TestProvider);
        let mut config = crate::config::schema::Config::default();
        config.agents.model = "claude-sonnet-5".into();
        let loop_ = Arc::new(crate::agent::agent_loop::AgentLoop::new(
            bus,
            provider,
            std::env::temp_dir(),
            config,
            None,
            None,
            None,
        ));
        let ctx = CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: "/model".into(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            "model",
            "/model",
            "",
            Some(loop_),
        );
        let out = CmdModelPreset.handle(&ctx).await;
        assert!(out.content.contains("Model: "));
        assert!(
            out.content.contains("(preset: default)"),
            "expected default preset label, got: {}",
            out.content
        );
    }

    use crate::providers::base::LLMProviderDyn;

    struct ModelCmdTestProvider;
    #[async_trait]
    impl LLMProviderDyn for ModelCmdTestProvider {
        fn api_key(&self) -> Option<String> {
            None
        }
        fn api_base(&self) -> Option<String> {
            None
        }
        fn extra_headers(&self) -> Option<HashMap<String, String>> {
            None
        }
        fn generation_settings(&self) -> &crate::providers::base::GenerationSettings {
            static SETTINGS: std::sync::OnceLock<crate::providers::base::GenerationSettings> =
                std::sync::OnceLock::new();
            SETTINGS.get_or_init(crate::providers::base::GenerationSettings::new)
        }
        fn generation_settings_mut(&mut self) -> &mut crate::providers::base::GenerationSettings {
            unimplemented!()
        }
        fn spec(&self) -> Option<&crate::providers::registry::ProviderSpec> {
            None
        }
        fn get_default_model(&self) -> String {
            "test".into()
        }
        async fn chat(
            &self,
            _: Vec<serde_json::Value>,
            _: Option<Vec<serde_json::Value>>,
            _: Option<String>,
            _: usize,
            _: Option<f32>,
            _: Option<String>,
            _: Option<serde_json::Value>,
        ) -> crate::providers::base::LLMResponse {
            crate::providers::base::LLMResponse::new()
        }
        async fn safe_chat(
            &self,
            _: Vec<serde_json::Value>,
            _: Option<Vec<serde_json::Value>>,
            _: Option<String>,
            _: usize,
            _: Option<f32>,
            _: Option<String>,
            _: Option<serde_json::Value>,
        ) -> crate::providers::base::LLMResponse {
            crate::providers::base::LLMResponse::new()
        }
        async fn chat_with_retry(
            &self,
            _: Vec<serde_json::Value>,
            _: Option<Vec<serde_json::Value>>,
            _: Option<String>,
            _: Option<usize>,
            _: Option<f32>,
            _: Option<String>,
            _: Option<serde_json::Value>,
        ) -> crate::providers::base::LLMResponse {
            crate::providers::base::LLMResponse::new()
        }
        async fn chat_stream_with_retry_boxed(
            &self,
            _: Vec<serde_json::Value>,
            _: Option<Vec<serde_json::Value>>,
            _: Option<String>,
            _: Option<usize>,
            _: Option<f32>,
            _: Option<String>,
            _: Option<serde_json::Value>,
            _: Option<crate::providers::base::BoxedStreamCallback>,
            _: Option<crate::providers::base::BoxedProgressCallback>,
        ) -> crate::providers::base::LLMResponse {
            crate::providers::base::LLMResponse::new()
        }
    }

    fn model_cmd_test_loop_with_preset() -> Arc<crate::agent::agent_loop::AgentLoop> {
        let bus = Arc::new(crate::bus::queue::MessageBus::new());
        let provider: Arc<dyn LLMProviderDyn> = Arc::new(ModelCmdTestProvider);
        let mut config = crate::config::schema::Config::default();
        config.agents.model = "claude-sonnet-5".into();
        config.providers.anthropic.api_key = "test-key".to_string();
        config.model_presets.insert(
            "fast".to_string(),
            crate::config::schema::ModelPresetConfig {
                model: "claude-haiku".to_string(),
                provider: "anthropic".to_string(),
                ..Default::default()
            },
        );
        Arc::new(crate::agent::agent_loop::AgentLoop::new(
            bus,
            provider,
            std::env::temp_dir(),
            config,
            None,
            None,
            None,
        ))
    }

    fn model_cmd_ctx(
        agent_loop: Arc<crate::agent::agent_loop::AgentLoop>,
        args: &str,
    ) -> CommandContext {
        CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: format!("/model {args}").trim().to_string(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            "model-cmd-session",
            "/model",
            args,
            Some(agent_loop),
        )
    }

    #[tokio::test]
    async fn model_command_with_valid_preset_name_confirms_switch() {
        let loop_ = model_cmd_test_loop_with_preset();
        let ctx = model_cmd_ctx(loop_, "fast");
        let out = CmdModelPreset.handle(&ctx).await;
        assert!(out.content.contains("fast"), "got: {}", out.content);
        assert!(out.content.contains("claude-haiku"), "got: {}", out.content);
    }

    #[tokio::test]
    async fn model_command_with_invalid_preset_name_lists_available() {
        let loop_ = model_cmd_test_loop_with_preset();
        let ctx = model_cmd_ctx(loop_, "not-a-real-preset");
        let out = CmdModelPreset.handle(&ctx).await;
        assert!(
            out.content.contains("Unknown model preset"),
            "got: {}",
            out.content
        );
        assert!(out.content.contains("default"), "got: {}", out.content);
        assert!(out.content.contains("fast"), "got: {}", out.content);
    }

    #[tokio::test]
    async fn model_command_default_keyword_clears_session_override() {
        let loop_ = model_cmd_test_loop_with_preset();

        // First switch to "fast" ...
        let switch_ctx = model_cmd_ctx(loop_.clone(), "fast");
        let switched = CmdModelPreset.handle(&switch_ctx).await;
        assert!(switched.content.contains("fast"));

        // ... then confirm the no-args view reflects it before clearing.
        let show_ctx = model_cmd_ctx(loop_.clone(), "");
        let shown = CmdModelPreset.handle(&show_ctx).await;
        assert!(
            shown.content.contains("(preset: fast)"),
            "got: {}",
            shown.content
        );

        // ... then clear back to "default" for the same session.
        let default_ctx = model_cmd_ctx(loop_.clone(), "default");
        let cleared = CmdModelPreset.handle(&default_ctx).await;
        assert!(
            cleared.content.contains("default"),
            "got: {}",
            cleared.content
        );

        let show_after_ctx = model_cmd_ctx(loop_, "");
        let shown_after = CmdModelPreset.handle(&show_after_ctx).await;
        assert!(
            shown_after.content.contains("(preset: default)"),
            "got: {}",
            shown_after.content
        );
    }

    fn mode_cmd_ctx(
        agent_loop: Arc<crate::agent::agent_loop::AgentLoop>,
        args: &str,
    ) -> CommandContext {
        CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: format!("/mode {args}").trim().to_string(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            "mode-cmd-session",
            "/mode",
            args,
            Some(agent_loop),
        )
    }

    #[tokio::test]
    async fn cmd_mode_reports_process_default_then_persists_and_clears() {
        let loop_ = model_cmd_test_loop_with_preset();
        let shown = CmdMode.handle(&mode_cmd_ctx(loop_.clone(), "")).await;
        assert!(
            shown
                .content
                .contains("Agent mode: standard (process default)"),
            "got: {}",
            shown.content
        );

        let switched = CmdMode
            .handle(&mode_cmd_ctx(loop_.clone(), "minimal"))
            .await;
        assert!(
            switched.content.contains("set to 'minimal'"),
            "got: {}",
            switched.content
        );
        let after_switch = CmdMode.handle(&mode_cmd_ctx(loop_.clone(), "")).await;
        assert!(
            after_switch
                .content
                .contains("Agent mode: minimal (session override)"),
            "got: {}",
            after_switch.content
        );

        let cleared = CmdMode
            .handle(&mode_cmd_ctx(loop_.clone(), "default"))
            .await;
        assert!(
            cleared.content.contains("process default"),
            "got: {}",
            cleared.content
        );
        let after_clear = CmdMode.handle(&mode_cmd_ctx(loop_, "")).await;
        assert!(
            after_clear
                .content
                .contains("Agent mode: standard (process default)"),
            "got: {}",
            after_clear.content
        );
    }

    #[tokio::test]
    async fn cmd_mode_rejects_unknown() {
        let loop_ = model_cmd_test_loop_with_preset();
        let out = CmdMode.handle(&mode_cmd_ctx(loop_, "ptc")).await;
        assert!(
            out.content.contains("Unknown agent mode 'ptc'"),
            "got: {}",
            out.content
        );
    }

    fn workspace_cmd_ctx(
        agent_loop: Arc<crate::agent::agent_loop::AgentLoop>,
        args: &str,
    ) -> CommandContext {
        CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: format!("/workspace {args}").trim().to_string(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            "workspace-cmd-session",
            "/workspace",
            args,
            Some(agent_loop),
        )
    }

    #[tokio::test]
    async fn cmd_workspace_reports_process_default_with_no_args() {
        let loop_ = model_cmd_test_loop_with_preset();
        let ctx = workspace_cmd_ctx(loop_, "");
        let out = CmdWorkspace.handle(&ctx).await;
        assert!(
            out.content.starts_with("Workspace: "),
            "got: {}",
            out.content
        );
        assert!(out.content.contains("(access: "), "got: {}", out.content);
    }

    #[tokio::test]
    async fn cmd_workspace_switches_session_scope_and_reports_it_back() {
        let loop_ = model_cmd_test_loop_with_preset();
        let dir = tempfile::tempdir().unwrap();

        let switch_ctx = workspace_cmd_ctx(loop_.clone(), dir.path().to_str().unwrap());
        let switched = CmdWorkspace.handle(&switch_ctx).await;
        assert!(
            switched.content.contains(dir.path().to_str().unwrap()),
            "got: {}",
            switched.content
        );
        assert!(
            switched.content.contains("(restricted)"),
            "got: {}",
            switched.content
        );

        let show_ctx = workspace_cmd_ctx(loop_, "");
        let shown = CmdWorkspace.handle(&show_ctx).await;
        assert!(
            shown.content.contains(dir.path().to_str().unwrap()),
            "got: {}",
            shown.content
        );
    }

    #[tokio::test]
    async fn cmd_workspace_default_clears_override() {
        let loop_ = model_cmd_test_loop_with_preset();
        let dir = tempfile::tempdir().unwrap();

        let switch_ctx = workspace_cmd_ctx(loop_.clone(), dir.path().to_str().unwrap());
        CmdWorkspace.handle(&switch_ctx).await;

        let clear_ctx = workspace_cmd_ctx(loop_.clone(), "default");
        let cleared = CmdWorkspace.handle(&clear_ctx).await;
        assert!(
            cleared.content.contains("cleared"),
            "got: {}",
            cleared.content
        );

        let show_ctx = workspace_cmd_ctx(loop_, "");
        let shown = CmdWorkspace.handle(&show_ctx).await;
        assert!(
            !shown.content.contains(dir.path().to_str().unwrap()),
            "got: {}",
            shown.content
        );
    }

    #[tokio::test]
    async fn cmd_workspace_rejects_relative_or_missing_path_with_error_reply() {
        let loop_ = model_cmd_test_loop_with_preset();
        let ctx = workspace_cmd_ctx(loop_, "relative/dir");
        let out = CmdWorkspace.handle(&ctx).await;
        assert!(out.content.starts_with("Error:"), "got: {}", out.content);
    }

    fn goal_cmd_ctx(
        agent_loop: Arc<crate::agent::agent_loop::AgentLoop>,
        args: &str,
    ) -> CommandContext {
        CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: format!("/goal {args}").trim().to_string(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            "goal-cmd-session",
            "/goal",
            args,
            Some(agent_loop),
        )
    }

    #[tokio::test]
    async fn cmd_goal_reports_usage_with_no_active_goal_and_no_args() {
        let loop_ = model_cmd_test_loop_with_preset();
        let ctx_clear = goal_cmd_ctx(Arc::clone(&loop_), "clear");
        let _out = CmdGoal.handle(&ctx_clear).await;
        let ctx = goal_cmd_ctx(loop_, "");
        let out = CmdGoal.handle(&ctx).await;
        assert!(out.content.starts_with("Usage:"), "got: {}", out.content);
    }

    #[tokio::test]
    async fn cmd_goal_start_status_and_cancel_round_trip() {
        let loop_ = model_cmd_test_loop_with_preset();

        let clear_ctx = goal_cmd_ctx(loop_.clone(), "clear");
        CmdGoal.handle(&clear_ctx).await;
        let start_ctx = goal_cmd_ctx(loop_.clone(), "ship the feature");
        let started = CmdGoal.handle(&start_ctx).await;
        assert!(
            started.content.contains("ship the feature"),
            "got: {}",
            started.content
        );

        let status_ctx = goal_cmd_ctx(loop_.clone(), "");
        let status = CmdGoal.handle(&status_ctx).await;
        assert!(
            status.content.contains("ship the feature"),
            "got: {}",
            status.content
        );

        let cancel_ctx = goal_cmd_ctx(loop_.clone(), "cancel");
        let cancelled = CmdGoal.handle(&cancel_ctx).await;
        assert!(
            cancelled.content.contains("cancelled"),
            "got: {}",
            cancelled.content
        );

        let after_ctx = goal_cmd_ctx(loop_, "");
        let after = CmdGoal.handle(&after_ctx).await;
        assert!(
            after.content.starts_with("Usage:"),
            "got: {}",
            after.content
        );
    }

    #[tokio::test]
    async fn cmd_goal_refuses_second_goal_while_one_is_active() {
        let loop_ = model_cmd_test_loop_with_preset();
        CmdGoal
            .handle(&goal_cmd_ctx(loop_.clone(), "first objective"))
            .await;
        let out = CmdGoal
            .handle(&goal_cmd_ctx(loop_, "second objective"))
            .await;
        assert!(out.content.starts_with("Error:"), "got: {}", out.content);
    }

    #[tokio::test]
    async fn cmd_new_clears_active_goal_but_keeps_other_metadata() {
        let loop_ = model_cmd_test_loop_with_preset();
        let session_key = "new-cmd-goal-session";
        let new_ctx = |args: &str| {
            CommandContext::with_options(
                InboundMessage {
                    channel: "cli".into(),
                    sender_id: "user".into(),
                    chat_id: "direct".into(),
                    content: "/new".to_string(),
                    timestamp: Utc::now(),
                    media: vec![],
                    metadata: Default::default(),
                    session_key_override: None,
                    request_id: None,
                },
                None,
                session_key,
                "/new",
                args,
                Some(loop_.clone()),
            )
        };

        CmdGoal
            .handle(&goal_cmd_ctx_with_key(
                loop_.clone(),
                session_key,
                "an active goal",
            ))
            .await;
        {
            let mut session_manager = loop_.session_manager.lock().unwrap();
            let session = session_manager.get_or_create_session(session_key);
            session
                .metadata
                .insert("unrelated".to_string(), serde_json::json!("keep-me"));
            session.update_usage(crate::providers::base::LLMUsage {
                input_tokens: Some(10),
                output_tokens: Some(2),
                ..crate::providers::base::LLMUsage::new()
            });
            let snapshot = session.clone();
            session_manager.save(snapshot).unwrap();
        }
        assert!(
            crate::session::goal_state::sustained_goal_active(
                &loop_
                    .session_manager
                    .lock()
                    .unwrap()
                    .get_or_create_session(session_key)
                    .metadata
            ),
            "goal should be active before /new"
        );

        CmdNew.handle(&new_ctx("")).await;

        let mut session_manager = loop_.session_manager.lock().unwrap();
        let session = session_manager.get_or_create_session(session_key);
        assert!(
            !crate::session::goal_state::sustained_goal_active(&session.metadata),
            "goal should be cleared by /new"
        );
        assert_eq!(
            session.metadata.get("unrelated"),
            Some(&serde_json::json!("keep-me"))
        );
        assert!(
            !session
                .metadata
                .contains_key(crate::session::SESSION_TOKEN_USAGE_KEY)
        );
    }

    fn goal_cmd_ctx_with_key(
        agent_loop: Arc<crate::agent::agent_loop::AgentLoop>,
        session_key: &str,
        args: &str,
    ) -> CommandContext {
        CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: format!("/goal {args}").trim().to_string(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            session_key,
            "/goal",
            args,
            Some(agent_loop),
        )
    }

    #[tokio::test]
    async fn handle_with_agent_loop_and_no_tasks_reports_none_active() {
        use crate::providers::base::{GenerationSettings, LLMProviderDyn, LLMResponse};

        struct TestProvider;
        #[async_trait]
        impl LLMProviderDyn for TestProvider {
            fn api_key(&self) -> Option<String> {
                None
            }
            fn api_base(&self) -> Option<String> {
                None
            }
            fn extra_headers(&self) -> Option<HashMap<String, String>> {
                None
            }
            fn generation_settings(&self) -> &GenerationSettings {
                static SETTINGS: std::sync::OnceLock<GenerationSettings> =
                    std::sync::OnceLock::new();
                SETTINGS.get_or_init(GenerationSettings::new)
            }
            fn generation_settings_mut(&mut self) -> &mut GenerationSettings {
                unimplemented!()
            }
            fn spec(&self) -> Option<&crate::providers::registry::ProviderSpec> {
                None
            }
            fn get_default_model(&self) -> String {
                "test".into()
            }
            async fn chat(
                &self,
                _: Vec<serde_json::Value>,
                _: Option<Vec<serde_json::Value>>,
                _: Option<String>,
                _: usize,
                _: Option<f32>,
                _: Option<String>,
                _: Option<serde_json::Value>,
            ) -> LLMResponse {
                LLMResponse::new()
            }
            async fn safe_chat(
                &self,
                _: Vec<serde_json::Value>,
                _: Option<Vec<serde_json::Value>>,
                _: Option<String>,
                _: usize,
                _: Option<f32>,
                _: Option<String>,
                _: Option<serde_json::Value>,
            ) -> LLMResponse {
                LLMResponse::new()
            }
            async fn chat_with_retry(
                &self,
                _: Vec<serde_json::Value>,
                _: Option<Vec<serde_json::Value>>,
                _: Option<String>,
                _: Option<usize>,
                _: Option<f32>,
                _: Option<String>,
                _: Option<serde_json::Value>,
            ) -> LLMResponse {
                LLMResponse::new()
            }
            async fn chat_stream_with_retry_boxed(
                &self,
                _: Vec<serde_json::Value>,
                _: Option<Vec<serde_json::Value>>,
                _: Option<String>,
                _: Option<usize>,
                _: Option<f32>,
                _: Option<String>,
                _: Option<serde_json::Value>,
                _: Option<crate::providers::base::BoxedStreamCallback>,
                _: Option<crate::providers::base::BoxedProgressCallback>,
            ) -> LLMResponse {
                LLMResponse::new()
            }
        }

        let bus = Arc::new(crate::bus::queue::MessageBus::new());
        let provider: Arc<dyn LLMProviderDyn> = Arc::new(TestProvider);
        let loop_ = Arc::new(crate::agent::agent_loop::AgentLoop::new(
            bus,
            provider,
            std::env::temp_dir(),
            crate::config::schema::Config::default(),
            None,
            None,
            None,
        ));
        let out = CmdStop.handle(&stop_ctx(Some(loop_))).await;
        assert_eq!(out.content, "No active task to stop.");
    }

    #[test]
    fn format_dream_log_content_latest_with_diff() {
        let commit = CommitInfo {
            sha: "abcd1234".into(),
            message: "dream: test".into(),
            timestamp: "2026-04-04 12:00".into(),
        };
        let diff = "diff --git a/SOUL.md b/SOUL.md\n--- a/SOUL.md\n+++ b/SOUL.md\n@@ -1 +1 @@\n-old\n+new\n";
        let content = CmdDreamLog::format_dream_log_content(&commit, diff, None);

        assert!(content.contains("## Dream Update"));
        assert!(content.contains("Here is the latest change to the memory and skill files."));
        assert!(content.contains("- Commit: `abcd1234`"));
        assert!(content.contains("- Changed files: `SOUL.md`"));
        assert!(content.contains("Use `/dream-restore abcd1234` to undo this change."));
        assert!(content.contains("```diff"));
        assert!(content.contains("+new"));
    }

    #[test]
    fn format_dream_log_content_selected_without_diff() {
        let commit = CommitInfo {
            sha: "abcd1234".into(),
            message: "dream: test".into(),
            timestamp: "2026-04-04 12:00".into(),
        };
        let content = CmdDreamLog::format_dream_log_content(&commit, "", Some("abcd1234"));

        assert!(content.contains("Here is the selected change to the memory and skill files."));
        assert!(content.contains("No tracked memory or skill files changed."));
        assert!(
            content.contains("Dream recorded this version, but there is no file diff to display.")
        );
        assert!(!content.contains("```diff"));
    }

    #[test]
    fn format_restore_list_includes_commits_and_next_steps() {
        let commits = vec![
            CommitInfo {
                sha: "abcd1234".into(),
                message: "dream: latest\nextra".into(),
                timestamp: "2026-04-04 12:00".into(),
            },
            CommitInfo {
                sha: "bbbb2222".into(),
                message: "dream: older".into(),
                timestamp: "2026-04-04 08:00".into(),
            },
        ];
        let content = CmdDreamRestore::format_restore_list(&commits);

        assert!(content.contains("## Dream Restore"));
        assert!(content.contains("- `abcd1234` 2026-04-04 12:00 - dream: latest"));
        assert!(content.contains("- `bbbb2222` 2026-04-04 08:00 - dream: older"));
        assert!(content.contains("Preview a version with `/dream-log <sha>`"));
        assert!(content.contains("Restore a version with `/dream-restore <sha>`"));
    }

    #[test]
    fn format_mcp_list_empty() {
        let content = format_mcp_list(&[]);
        assert_eq!(content, "MCP servers (0 connected):");
    }

    #[test]
    fn format_mcp_list_single_url_server() {
        let servers = vec![("ems".to_string(), "https://ems.example.org/mcp".to_string())];
        let content = format_mcp_list(&servers);
        assert_eq!(
            content,
            "MCP servers (1 connected):\n- ems — https://ems.example.org/mcp"
        );
    }

    #[test]
    fn format_mcp_status_without_failures_matches_the_plain_list() {
        let servers = vec![("ems".to_string(), "https://ems.example.org/mcp".to_string())];
        assert_eq!(format_mcp_status(&servers, &[]), format_mcp_list(&servers));
    }

    #[test]
    fn format_mcp_status_lists_failed_servers_with_their_error() {
        let servers = vec![(
            "playwright".to_string(),
            "npx -y @playwright/mcp".to_string(),
        )];
        let failed = vec![(
            "firecrawl".to_string(),
            "MCP handshake failed: connection closed".to_string(),
        )];
        let content = format_mcp_status(&servers, &failed);
        assert_eq!(
            content,
            "MCP servers (1 connected):\n- playwright — npx -y @playwright/mcp\nFailed to connect (1):\n- firecrawl — MCP handshake failed: connection closed"
        );
    }

    #[test]
    fn format_mcp_status_with_only_failures_reports_zero_connected() {
        let failed = vec![("firecrawl".to_string(), "boom".to_string())];
        let content = format_mcp_status(&[], &failed);
        assert!(content.starts_with("MCP servers (0 connected):"));
        assert!(content.contains("- firecrawl — boom"));
    }

    #[test]
    fn format_mcp_list_multiple_servers_including_stdio() {
        let servers = vec![
            ("ems".to_string(), "https://ems.example.org/mcp".to_string()),
            (
                "filesystem".to_string(),
                "npx -y @modelcontextprotocol/server-filesystem".to_string(),
            ),
        ];
        let content = format_mcp_list(&servers);
        assert!(content.contains("MCP servers (2 connected):"));
        assert!(content.contains("- ems — https://ems.example.org/mcp"));
        assert!(content.contains("- filesystem — npx -y @modelcontextprotocol/server-filesystem"));
    }

    #[tokio::test]
    async fn mcp_list_without_agent_loop_returns_no_loop_message() {
        let ctx = CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: "/mcp-list".into(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            "mcp-list",
            "/mcp-list",
            "",
            None,
        );
        let out = CmdMcpList.handle(&ctx).await;
        assert!(
            out.content
                .contains("No agent available to execute command: /mcp-list")
        );
    }

    #[tokio::test]
    async fn mcp_preset_without_agent_loop_returns_no_loop_message() {
        let ctx = CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: "/mcp-preset list".into(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            "mcp-preset",
            "/mcp-preset list",
            "list",
            None,
        );
        let out = CmdMcpPreset.handle(&ctx).await;
        assert!(
            out.content
                .contains("No agent available to execute command: /mcp-preset")
        );
    }

    fn mcp_preset_test_context() -> CommandContext {
        CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: "/mcp-preset info".into(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            "mcp-preset",
            "/mcp-preset info",
            "info",
            None,
        )
    }

    #[test]
    fn mcp_preset_info_without_name_returns_usage() {
        let out = handle_mcp_preset_info(&mcp_preset_test_context(), "  ");
        assert!(out.content.contains("Usage: /mcp-preset info <name>"));
    }

    #[test]
    fn mcp_preset_info_rejects_invalid_name() {
        let out = handle_mcp_preset_info(&mcp_preset_test_context(), "bad name!");
        assert!(out.content.contains("invalid MCP preset name"));
    }

    #[test]
    fn parse_field_overrides_splits_key_value_pairs() {
        let overrides = parse_field_overrides("github_token=ghp_abc other_field=value2");
        assert_eq!(overrides.get("github_token"), Some(&"ghp_abc".to_string()));
        assert_eq!(overrides.get("other_field"), Some(&"value2".to_string()));
        assert_eq!(overrides.len(), 2);
    }

    #[test]
    fn parse_field_overrides_ignores_malformed_tokens() {
        let overrides = parse_field_overrides("no_equals_sign =empty_key key_only= trailing");
        assert!(overrides.is_empty());
    }

    #[test]
    fn parse_field_overrides_empty_string_yields_empty_map() {
        assert!(parse_field_overrides("").is_empty());
    }

    #[test]
    fn format_preset_list_shows_status_and_custom_servers() {
        let presets = vec![
            mcp_presets_api::load_mcp_presets("/no/such/file")
                .unwrap()
                .into_iter()
                .find(|p| p.name == "github")
                .unwrap(),
        ];
        let mut configured = HashMap::new();
        configured.insert("my-custom-server".to_string(), McpServerConfig::default());
        let content = format_preset_list(&presets, &configured);
        assert!(content.contains("- github (GitHub) — not_installed"));
        assert!(content.contains("Custom (non-preset) MCP servers:"));
        assert!(content.contains("- my-custom-server — configured"));
    }

    #[test]
    fn cleanup_skips_protected_dirs_and_bootstrap_files() {
        let workspace = tempfile::tempdir().expect("tempdir");
        let root = workspace.path();

        fs::create_dir_all(root.join("memory")).unwrap();
        fs::create_dir_all(root.join("sessions")).unwrap();
        fs::create_dir_all(root.join(".rust-bot/tool-results/default")).unwrap();
        fs::write(root.join("memory/MEMORY.md"), "keep").unwrap();
        fs::write(root.join("sessions/cli.json"), "keep").unwrap();
        fs::write(root.join("AGENTS.md"), "keep").unwrap();
        fs::write(root.join("HEARTBEAT.md"), "keep").unwrap();
        fs::write(root.join("scratch.txt"), "remove").unwrap();
        fs::write(
            root.join(".rust-bot/tool-results/default/abc.txt"),
            "remove",
        )
        .unwrap();

        let cleanable = CmdCleanup::list_cleanable_files(root, root).unwrap();
        let rel_paths: Vec<String> = cleanable
            .iter()
            .map(|path| {
                path.strip_prefix(root)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();

        let mut expected = vec![
            "scratch.txt".to_string(),
            ".rust-bot/tool-results/default/abc.txt".to_string(),
        ];
        let mut actual = rel_paths;
        expected.sort();
        actual.sort();
        assert_eq!(actual, expected);
    }

    // ── /subagents ───────────────────────────────────────────────────────────

    fn subagents_ctx(
        agent_loop: Option<Arc<crate::agent::agent_loop::AgentLoop>>,
        args: &str,
    ) -> CommandContext {
        let raw = format!("/subagents {args}").trim().to_string();
        CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: raw.clone(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            "cli:direct",
            raw,
            args,
            agent_loop,
        )
    }

    fn subagents_test_loop(acp_enabled: bool) -> Arc<crate::agent::agent_loop::AgentLoop> {
        let workspace = tempfile::tempdir().unwrap().keep();
        let mut config = crate::config::schema::Config::default();
        config.tools.acp.enabled = acp_enabled;
        Arc::new(crate::agent::agent_loop::AgentLoop::new(
            Arc::new(crate::bus::queue::MessageBus::new()),
            Arc::new(ModelCmdTestProvider),
            workspace,
            config,
            None,
            None,
            None,
        ))
    }

    #[tokio::test]
    async fn subagents_without_agent_loop_reports_no_agent() {
        let out = CmdSubagents.handle(&subagents_ctx(None, "")).await;
        assert_eq!(
            out.content,
            "No agent available to execute command: /subagents."
        );
    }

    #[tokio::test]
    async fn subagents_bad_token_replies_with_usage() {
        let out = CmdSubagents.handle(&subagents_ctx(None, "garbage")).await;
        assert_eq!(out.content, SubagentsFilter::USAGE);
    }

    #[tokio::test]
    async fn subagents_filters_select_the_sections() {
        let loop_ = subagents_test_loop(false);
        Arc::clone(&loop_.subagents).spawn(
            "list the open issues",
            Some("issue-lister"),
            Some("cli"),
            Some("direct"),
            Some("cli:direct"),
        );

        let all = CmdSubagents
            .handle(&subagents_ctx(Some(loop_.clone()), ""))
            .await
            .content;
        let spawn_at = all
            .find("Spawn tasks (runs, this process):")
            .expect("spawn section");
        let acp_at = all
            .find("Child agents are unavailable")
            .expect("acp section");
        assert!(spawn_at < acp_at, "spawn section comes first: {all}");
        assert!(all.contains("issue-lister"));
        assert!(all.contains("(* = this session)"));
        let all_explicit = CmdSubagents
            .handle(&subagents_ctx(Some(loop_.clone()), " ALL "))
            .await
            .content;
        assert_eq!(all, all_explicit);

        let spawn_only = CmdSubagents
            .handle(&subagents_ctx(Some(loop_.clone()), "spawn"))
            .await
            .content;
        assert!(spawn_only.contains("issue-lister"));
        assert!(!spawn_only.contains("Child agents"));

        let acp_only = CmdSubagents
            .handle(&subagents_ctx(Some(loop_), "acp"))
            .await
            .content;
        assert!(!acp_only.contains("Spawn tasks"));
        assert!(!acp_only.contains("issue-lister"));
    }

    #[tokio::test]
    async fn subagents_acp_section_reports_no_children_when_acp_is_enabled() {
        let loop_ = subagents_test_loop(true);
        let out = CmdSubagents
            .handle(&subagents_ctx(Some(loop_), "acp"))
            .await;
        assert_eq!(out.content, "No child agents.");
    }

    #[tokio::test]
    async fn subagents_routes_bare_and_argument_forms_to_the_handler() {
        let mut router = CommandRouter::new();
        register_builtin_commands(&mut router);

        for text in ["/subagents", "/subagents acp", "/SUBAGENTS Spawn"] {
            let mut ctx = subagents_ctx(None, "");
            ctx.raw = text.to_string();
            let out = router.dispatch(&mut ctx).await.expect(text);
            assert!(
                out.content.contains("/subagents"),
                "{text}: {}",
                out.content
            );
        }
        let mut bad = subagents_ctx(None, "");
        bad.raw = "/subagents nonsense".to_string();
        let out = router.dispatch(&mut bad).await.unwrap();
        assert_eq!(out.content, SubagentsFilter::USAGE);

        let mut leak = subagents_ctx(None, "");
        leak.raw = "/subagentsfoo".to_string();
        assert!(router.dispatch(&mut leak).await.is_none());
    }

    #[test]
    fn help_lists_subagents() {
        assert!(build_help_text().contains("/subagents [spawn|acp|all]"));
    }

    // ── /revoke ───────────────────────────────────────────────────────────────

    /// Hook that keeps pre-approved tool calls: `held` says whether any are active,
    /// and `revocations` counts how often it was asked to forget them.
    struct GrantKeepingHook {
        held: std::sync::Mutex<bool>,
        revocations: std::sync::atomic::AtomicUsize,
    }

    impl GrantKeepingHook {
        fn new(held: bool) -> Arc<Self> {
            Arc::new(Self {
                held: std::sync::Mutex::new(held),
                revocations: std::sync::atomic::AtomicUsize::new(0),
            })
        }
    }

    #[async_trait]
    impl crate::agent::hook::AgentHook for GrantKeepingHook {
        fn revoke_grants(&self, _channel: &str, _chat_id: &str) -> Option<bool> {
            self.revocations
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Some(std::mem::replace(&mut *self.held.lock().unwrap(), false))
        }
    }

    fn loop_with_hook(
        hook: Option<Arc<dyn crate::agent::hook::AgentHook>>,
    ) -> Arc<crate::agent::agent_loop::AgentLoop> {
        let provider: Arc<dyn LLMProviderDyn> = Arc::new(ModelCmdTestProvider);
        let mut config = crate::config::schema::Config::default();
        config.agents.model = "claude-sonnet-5".into();
        config.providers.anthropic.api_key = "test-key".to_string();
        Arc::new(crate::agent::agent_loop::AgentLoop::new(
            Arc::new(crate::bus::queue::MessageBus::new()),
            provider,
            std::env::temp_dir(),
            config,
            None,
            None,
            hook.map(|hook| vec![hook]),
        ))
    }

    fn cli_command_ctx(
        agent_loop: Arc<crate::agent::agent_loop::AgentLoop>,
        text: &str,
    ) -> CommandContext {
        CommandContext::with_options(
            InboundMessage {
                channel: "cli".into(),
                sender_id: "user".into(),
                chat_id: "direct".into(),
                content: text.to_string(),
                timestamp: Utc::now(),
                media: vec![],
                metadata: Default::default(),
                session_key_override: None,
                request_id: None,
            },
            None,
            "revoke-cmd-session",
            text,
            "",
            Some(agent_loop),
        )
    }

    #[test]
    fn revoke_reply_says_what_happened() {
        assert!(revoke_reply(Some(true)).contains("revoked"));
        assert!(revoke_reply(Some(false)).contains("no tool calls are pre-approved"));
        assert!(revoke_reply(None).contains("confirmation is off"));
    }

    #[tokio::test]
    async fn revoke_forgets_the_hooks_grants_and_says_so() {
        let hook = GrantKeepingHook::new(true);
        let loop_ = loop_with_hook(Some(hook.clone()));

        let first = CmdRevoke
            .handle(&cli_command_ctx(loop_.clone(), "/revoke"))
            .await;
        let second = CmdRevoke.handle(&cli_command_ctx(loop_, "/revoke")).await;

        assert_eq!(first.content, revoke_reply(Some(true)));
        assert_eq!(second.content, revoke_reply(Some(false)));
    }

    #[tokio::test]
    async fn revoke_without_a_confirmation_hook_explains_there_is_nothing_to_revoke() {
        let loop_ = loop_with_hook(None);

        let out = CmdRevoke.handle(&cli_command_ctx(loop_, "/revoke")).await;

        assert_eq!(out.content, revoke_reply(None));
    }

    #[tokio::test]
    async fn new_session_forgets_the_pre_approved_tool_calls() {
        let hook = GrantKeepingHook::new(true);
        let loop_ = loop_with_hook(Some(hook.clone()));

        CmdNew.handle(&cli_command_ctx(loop_, "/new")).await;

        assert_eq!(
            hook.revocations.load(std::sync::atomic::Ordering::SeqCst),
            1
        );
        assert!(!*hook.held.lock().unwrap());
    }

    #[test]
    fn revoke_is_a_known_command_with_its_slash_name() {
        assert_eq!("revoke".parse::<ChatCommand>(), Ok(ChatCommand::Revoke));
        assert_eq!(ChatCommand::Revoke.to_string(), "/revoke");
        assert!(build_help_text().contains("/revoke"));
    }

    // ── /skills-review ────────────────────────────────────────────────────────

    fn sample_proposal(id: &str, reason: Option<&str>, operation: SkillOperation) -> SkillProposal {
        SkillProposal {
            id: id.to_string(),
            created_at: "2026-11-25T10:00:00+00:00".to_string(),
            origin: "dream".to_string(),
            reason: reason.map(str::to_string),
            operation,
        }
    }

    fn create_operation(name: &str) -> SkillOperation {
        SkillOperation::Create {
            name: name.to_string(),
            content: format!(
                "---\nname: {name}\ndescription: Use when testing.\n---\n\nStep one.\n"
            ),
        }
    }

    #[test]
    fn skills_review_list_shows_ids_actions_and_previews() {
        let long_reason = "x".repeat(200);
        let proposals = vec![
            sample_proposal(
                "1",
                Some("Clear the cache first"),
                create_operation("deploy"),
            ),
            sample_proposal(
                "2",
                None,
                SkillOperation::Patch {
                    name: "weather".into(),
                    old_string: "wttr.in".into(),
                    new_string: "open-meteo\nwith  spaces".into(),
                    file_path: None,
                    replace_all: false,
                },
            ),
            sample_proposal("3", Some(&long_reason), create_operation("long")),
        ];
        let content = CmdSkillsReview::format_proposal_list(&proposals);
        assert!(content.contains("## Skill Proposals"));
        assert!(content.contains("- `1` create `deploy` - Clear the cache first"));
        assert!(content.contains("- `2` patch SKILL.md `weather` - open-meteo with spaces"));
        assert!(content.contains(&format!("- `3` create `long` - {}…", "x".repeat(80))));
        assert!(content.contains("/skills-review accept <id>|all"));
    }

    #[test]
    fn skills_review_list_without_proposals_says_so() {
        assert_eq!(
            CmdSkillsReview::format_proposal_list(&[]),
            "No skill proposals are waiting for review."
        );
    }

    #[test]
    fn skills_review_detail_shows_the_full_change() {
        let create = sample_proposal("4", Some("A lesson"), create_operation("deploy"));
        let content = CmdSkillsReview::format_proposal_detail(&create);
        assert!(content.contains("## Skill Proposal `4`"));
        assert!(content.contains("- Change: create `deploy`"));
        assert!(content.contains("- Reason: A lesson"));
        assert!(content.contains("```markdown\n---\nname: deploy"));
        assert!(content.contains("/skills-review accept 4"));

        let patch = sample_proposal(
            "5",
            None,
            SkillOperation::Patch {
                name: "weather".into(),
                old_string: "old line".into(),
                new_string: "new line".into(),
                file_path: Some("references/api.md".into()),
                replace_all: true,
            },
        );
        let content = CmdSkillsReview::format_proposal_detail(&patch);
        assert!(content.contains("- Change: patch references/api.md `weather`"));
        assert!(content.contains("Replaces every occurrence:\n```diff\n-old line\n+new line\n```"));
        assert!(!content.contains("- Reason:"));
    }

    #[test]
    fn skills_review_accept_and_reject_results_are_listed_per_id() {
        let accepted = CmdSkillsReview::format_accept_results(
            &[
                (
                    "1".to_string(),
                    Ok(SkillChange {
                        message: "Skill 'deploy' created.".into(),
                        path: PathBuf::from("skills/deploy/SKILL.md"),
                    }),
                ),
                (
                    "2".to_string(),
                    Err("Proposal `2` no longer applies.".into()),
                ),
            ],
            Some("abcd1234"),
        );
        assert!(accepted.contains("- `1`: Skill 'deploy' created."));
        assert!(accepted.contains("- `2`: not applied. Proposal `2` no longer applies."));
        assert!(accepted.contains("undo with `/dream-restore abcd1234`"));

        let rejected = CmdSkillsReview::format_reject_results(&[
            (
                "3".to_string(),
                Ok(sample_proposal("3", None, create_operation("deploy"))),
            ),
            (
                "9".to_string(),
                Err("No pending skill proposal `9`.".into()),
            ),
        ]);
        assert!(rejected.contains("- `3`: dropped create `deploy`."));
        assert!(rejected.contains("- `9`: No pending skill proposal `9`."));
    }

    #[test]
    fn skills_review_accept_all_applies_and_commits_the_skills() {
        let workspace = tempfile::tempdir().unwrap();
        let builtin = tempfile::tempdir().unwrap();
        let git = GitStore::new(
            workspace.path().to_path_buf(),
            crate::utils::gitstore::memory_tracked_paths(),
        );
        git.init();
        let skills = Arc::new(SkillStore::new(
            workspace.path(),
            Some(builtin.path().to_path_buf()),
            SkillLimits::default(),
        ));
        let proposals = SkillProposalStore::new(workspace.path(), skills);
        proposals
            .propose(create_operation("one"), "dream", None)
            .unwrap();
        proposals
            .propose(create_operation("two"), "dream", None)
            .unwrap();

        let content = CmdSkillsReview::accept(&proposals, &git, &ProposalTarget::All);

        assert!(content.contains("- `1`: Skill 'one' created."), "{content}");
        assert!(content.contains("- `2`: Skill 'two' created."), "{content}");
        assert!(proposals.list().is_empty());
        let head = &git.log(1)[0];
        assert_eq!(head.message, "skills: accept 1, 2");
        assert!(content.contains(&head.sha));
        assert!(workspace.path().join("skills/one/SKILL.md").is_file());
    }

    #[test]
    fn skills_review_reject_all_drops_every_proposal() {
        let workspace = tempfile::tempdir().unwrap();
        let builtin = tempfile::tempdir().unwrap();
        let skills = Arc::new(SkillStore::new(
            workspace.path(),
            Some(builtin.path().to_path_buf()),
            SkillLimits::default(),
        ));
        let proposals = SkillProposalStore::new(workspace.path(), skills);
        assert_eq!(
            CmdSkillsReview::reject(&proposals, &ProposalTarget::All),
            "No skill proposals are waiting for review."
        );
        proposals
            .propose(create_operation("one"), "dream", None)
            .unwrap();
        let content = CmdSkillsReview::reject(&proposals, &ProposalTarget::All);
        assert!(content.contains("- `1`: dropped create `one`."));
        assert!(proposals.list().is_empty());
        assert!(!workspace.path().join("skills/one").exists());
    }

    #[tokio::test]
    async fn dream_log_and_restore_receive_their_sha_argument() {
        let mut router = CommandRouter::new();
        register_builtin_commands(&mut router);
        for command in ["/dream-log abcd1234", "/dream-restore abcd1234"] {
            let name = command
                .split_whitespace()
                .next()
                .unwrap()
                .trim_start_matches('/');
            let mut ctx = CommandContext::new(
                InboundMessage {
                    channel: "cli".into(),
                    sender_id: "user".into(),
                    chat_id: "direct".into(),
                    content: command.into(),
                    timestamp: Utc::now(),
                    media: vec![],
                    metadata: Default::default(),
                    session_key_override: None,
                    request_id: None,
                },
                None,
                name,
                command,
            );
            let reply = router.dispatch(&mut ctx).await.expect("routed");
            assert_eq!(ctx.args.trim(), "abcd1234", "{command}");
            assert!(reply.content.contains("No agent available"), "{command}");
        }
    }
}
