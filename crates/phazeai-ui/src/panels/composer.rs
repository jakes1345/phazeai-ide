use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use floem::{
    ext_event::create_signal_from_channel,
    reactive::{create_effect, create_rw_signal, RwSignal, SignalGet, SignalUpdate},
    views::{container, dyn_stack, h_stack, label, scroll, text_input, v_stack, Decorators},
    IntoView,
};
use phazeai_core::context::system_prompt::{collect_git_info, SystemPromptBuilder};
use phazeai_core::cost::metered_call;
use phazeai_core::git::{Content, Snapshot};
use phazeai_core::tools::{BashTool, ToolApprovalManager, ToolPermission, ToolRegistry};
use phazeai_core::{Agent, AgentEvent, ApprovalFn, Checkpoints, RunChange, Settings};
use serde_json::Value;

use super::diff_review::{change_text, diff_view_rows, DiffViewRow};
use crate::components::button::{phaze_button, ButtonVariant};
use crate::domain_state::IdeState;
use crate::util::safe_get;

// ── Approval Mode ─────────────────────────────────────────────────────────────

/// The three composer approval modes exposed in the UI.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ComposerApprovalMode {
    /// Auto-approve every tool call (existing behavior, now explicit).
    AutoAll,
    /// Auto-approve read-only tools; require approval for write/bash/destructive.
    ApproveDestructive,
    /// Require approval before every tool call.
    ApproveAll,
}

impl ComposerApprovalMode {
    fn label(self) -> &'static str {
        match self {
            Self::AutoAll => "Auto-approve all",
            Self::ApproveDestructive => "Approve destructive",
            Self::ApproveAll => "Approve all",
        }
    }

    fn next(self) -> Self {
        match self {
            Self::AutoAll => Self::ApproveDestructive,
            Self::ApproveDestructive => Self::ApproveAll,
            Self::ApproveAll => Self::AutoAll,
        }
    }

    /// Decide whether a tool+params pair requires user approval under this mode.
    fn needs_approval(self, tool_name: &str, params: &Value) -> bool {
        match self {
            Self::AutoAll => false,
            Self::ApproveDestructive => {
                // Only block Write, Execute, or Destructive — not ReadOnly.
                let perm = ToolApprovalManager::default().classify_tool(tool_name, params);
                perm != ToolPermission::ReadOnly
            }
            // Every call, read-only ones (read_file, code_search, `ls`) included.
            Self::ApproveAll => true,
        }
    }
}

// ── Composer Event Types ─────────────────────────────────────────────────────

#[derive(Clone, Debug)]
enum ComposerUpdate {
    /// Agent is thinking (new iteration).
    Thinking(usize),
    /// Partial streamed text from agent.
    TextDelta(String),
    /// Tool execution started.
    ToolStart { name: String, params: Value },
    /// Tool execution finished.
    ToolResult {
        name: String,
        success: bool,
        summary: String,
    },
    /// A tool call waiting for the user's answer, which goes back on `reply`
    /// (that call's own channel).
    ToolApprovalRequest {
        name: String,
        params: Value,
        /// For a file write: the file as it is and as the write would leave
        /// it, to review (and keep only some of) before answering (the
        /// agent's diff hook). `None` for other tools.
        change: Option<(String, String)>,
        reply: SyncSender<ApprovalResponse>,
    },
    /// Agent run completed.
    Done { iterations: usize },
    /// Error occurred.
    Err(String),
    /// The files the run changed, once it has finished.
    DiffOutput(Vec<DiffCard>),
    /// MCP stdio server(s) restarted.
    McpStatus(String),
    /// Something worth knowing about this run (e.g. context was compacted).
    Notice(String),
    /// One model call's tokens, for the token and cost meter, with the model
    /// to price them at (`None`: not known, counted without a price).
    CallUsage {
        usage: phazeai_core::llm::Usage,
        billed: Option<(phazeai_core::llm::ProviderId, String)>,
    },
}

/// One file a run changed, as the list under the run shows it.
#[derive(Clone, Debug)]
struct DiffCard {
    file: String,
    /// What to know about it, e.g. that Undo doesn't cover it.
    note: Option<String>,
    diff: String,
}

#[derive(Clone, Debug)]
struct EventLogEntry {
    kind: EventKind,
    text: String,
    /// Optional file/path extracted from tool params — shown distinctly.
    path: Option<String>,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
enum EventKind {
    Thinking,
    Text,
    ToolStart,
    ToolResult,
    ApprovalPending,
    Done,
    Error,
    Diff,
    Warning,
}

// ── Pending approval request ─────────────────────────────────────────────────

#[derive(Clone, Debug)]
struct PendingApproval {
    tool_name: String,
    params: Value,
    /// The change a file write would make (see `ToolApprovalRequest`).
    change: Option<(String, String)>,
    /// The waiting call's own answer channel.
    reply: SyncSender<ApprovalResponse>,
}

impl PendingApproval {
    /// Answer the call this prompt shows, and only that call. Never blocks:
    /// the call takes one answer, and once it has stopped waiting (answered,
    /// timed out) the answer goes nowhere.
    fn answer(&self, response: ApprovalResponse) {
        let _ = self.reply.try_send(response);
    }
}

// Channel message used to deliver approval decision back to the agent thread.
#[derive(Clone, Debug)]
enum ApprovalResponse {
    Approved,
    Denied,
    /// For a file write: write only the hunks marked true, by index in
    /// `phazeai_core::review::hunks(before, after)`.
    Keep(Vec<bool>),
}

/// How long a tool call waits for the user's answer before it counts as denied.
const APPROVAL_TIMEOUT: Duration = Duration::from_secs(300);

/// The approval function the agent gets in `mode` (in Auto-approve all it
/// gets none). A call that needs an answer sends a `ToolApprovalRequest` with
/// a reply channel of its own and waits on that channel alone, so a click can
/// only answer the call its prompt shows. A call that needs none opens no
/// prompt.
fn approval_fn(mode: ComposerApprovalMode, updates: SyncSender<ComposerUpdate>) -> ApprovalFn {
    Box::new(move |tool_name: String, params: Value| {
        let updates = updates.clone();
        // An `ask` rule asks whatever the mode would do.
        let must_ask = phazeai_core::permissions::rule_says_ask();
        // Outside "Auto-approve all", a file write is put to the user by the
        // diff hook (`diff_hook`), with the change itself to look at; asking
        // here as well would only ask twice, the first time blind.
        let reviewed = reviews_writes(mode) && is_reviewed_write(&tool_name);
        Box::pin(async move {
            if reviewed || (!must_ask && !mode.needs_approval(&tool_name, &params)) {
                return true;
            }
            let (reply, answer) = std::sync::mpsc::sync_channel(1);
            let _ = updates.send(ComposerUpdate::ToolApprovalRequest {
                name: tool_name,
                params,
                change: None,
                reply,
            });
            // Wait off the runtime's thread; no answer in time counts as Deny.
            let answer = tokio::task::spawn_blocking(move || {
                answer
                    .recv_timeout(APPROVAL_TIMEOUT)
                    .unwrap_or(ApprovalResponse::Denied)
            })
            .await
            .unwrap_or(ApprovalResponse::Denied);
            matches!(answer, ApprovalResponse::Approved)
        })
    })
}

/// Whether a run in `mode` shows file writes as a diff to approve. In
/// "Auto-approve all" nothing is asked, writes included.
fn reviews_writes(mode: ComposerApprovalMode) -> bool {
    mode != ComposerApprovalMode::AutoAll
}

/// The tools whose writes the agent's diff hook gates: it plans the write
/// (`Tool::plan_write`), shows the change and commits that same plan.
fn is_reviewed_write(tool_name: &str) -> bool {
    matches!(tool_name, "write_file" | "edit_file")
}

/// The agent's diff hook for a run that reviews writes: each planned file
/// write is put to the user as its diff and waits for the answer, exactly as
/// other tool calls do (its own reply channel, Deny on timeout). Approve
/// writes the change shown, Keep only the hunks kept; Deny writes nothing.
fn diff_hook(
    updates: SyncSender<ComposerUpdate>,
    root: std::path::PathBuf,
) -> phazeai_core::agent::DiffHookFn {
    Box::new(move |path: String, before: String, after: String| {
        let updates = updates.clone();
        // Shown relative to the workspace, as the rest of the panel does.
        let shown = std::path::Path::new(&path)
            .strip_prefix(&root)
            .map(|p| p.display().to_string())
            .unwrap_or(path);
        Box::pin(async move {
            let (reply, answer) = std::sync::mpsc::sync_channel(1);
            let _ = updates.send(ComposerUpdate::ToolApprovalRequest {
                name: "write".to_string(),
                params: serde_json::json!({ "path": shown }),
                change: Some((before, after)),
                reply,
            });
            let answer = tokio::task::spawn_blocking(move || {
                answer
                    .recv_timeout(APPROVAL_TIMEOUT)
                    .unwrap_or(ApprovalResponse::Denied)
            })
            .await
            .unwrap_or(ApprovalResponse::Denied);
            match answer {
                ApprovalResponse::Approved => phazeai_core::agent::DiffAnswer::Approve,
                ApprovalResponse::Denied => phazeai_core::agent::DiffAnswer::Reject,
                ApprovalResponse::Keep(keep) => phazeai_core::agent::DiffAnswer::Keep(keep),
            }
        })
    })
}

// ── Composer Panel ───────────────────────────────────────────────────────────

/// Multi-file AI agent panel. Runs the full Agent with all tools and streams
/// events. Includes workspace display, approval-mode toggle, tool visibility,
/// and a no-git-repo warning banner.
pub fn composer_panel(state: IdeState) -> impl IntoView {
    let theme = state.workbench.theme;
    let task_input = create_rw_signal(String::new());
    let is_running = create_rw_signal(false);
    let event_log: RwSignal<Vec<EventLogEntry>> = create_rw_signal(Vec::new());
    let diff_cards: RwSignal<Vec<DiffCard>> = create_rw_signal(Vec::new());
    let agent_text = create_rw_signal(String::new());
    let cancel_token: RwSignal<Option<Arc<AtomicBool>>> = create_rw_signal(None);

    // Approval mode — default to ApproveDestructive for safer beta experience.
    let approval_mode: RwSignal<ComposerApprovalMode> =
        create_rw_signal(ComposerApprovalMode::ApproveDestructive);

    // Pending approval — Some when the agent is waiting for the user.
    let pending_approval: RwSignal<Option<PendingApproval>> = create_rw_signal(None);
    // For a pending file write: one entry per hunk, kept (true) or undone.
    let pending_keep: RwSignal<Vec<bool>> = create_rw_signal(Vec::new());

    // What each run wrote through the agent's file tools, so "Undo last run"
    // can put it back; `undoable` counts the runs that can be undone.
    let checkpoints: SharedCheckpoints = Arc::new(Mutex::new(Checkpoints::new()));
    let undoable = create_rw_signal(0usize);

    // Whether the workspace is a git repo.
    let is_git_repo: RwSignal<bool> = create_rw_signal(true);

    // Check git repo status on load and whenever workspace changes.
    {
        let workspace = state.project.workspace_root;
        create_effect(move |_| {
            let ws = workspace.get();
            let has_git = std::path::Path::new(&ws).join(".git").exists()
                || phazeai_core::process::std_command("git")
                    .args(["rev-parse", "--is-inside-work-tree"])
                    .current_dir(&ws)
                    .output()
                    .map(|o| o.status.success())
                    .unwrap_or(false);
            is_git_repo.set(has_git);
        });
    }

    // Single channel pair for all agent updates — created once.
    let (update_tx, update_rx) = std::sync::mpsc::sync_channel::<ComposerUpdate>(512);
    let update_signal = create_signal_from_channel(update_rx);

    // Process incoming updates from the agent thread.
    let update_checkpoints = checkpoints.clone();
    create_effect(move |_| {
        if let Some(update) = update_signal.get() {
            match update {
                ComposerUpdate::Thinking(iter) => {
                    // Clear any stale pending approval on a new iteration.
                    pending_approval.set(None);
                    event_log.update(|log| {
                        log.push(EventLogEntry {
                            kind: EventKind::Thinking,
                            text: format!("Iteration {}", iter),
                            path: None,
                        });
                        if log.len() > 500 {
                            log.drain(0..log.len() - 500);
                        }
                    });
                }
                ComposerUpdate::TextDelta(text) => {
                    agent_text.set(text);
                }
                ComposerUpdate::ToolStart { name, params } => {
                    let path = extract_path_from_params(&name, &params);
                    let display = format_tool_display(&name, &params);
                    event_log.update(|log| {
                        log.push(EventLogEntry {
                            kind: EventKind::ToolStart,
                            text: display,
                            path,
                        });
                    });
                }
                ComposerUpdate::ToolResult {
                    name,
                    success,
                    summary,
                } => {
                    let icon = if success { "+" } else { "x" };
                    event_log.update(|log| {
                        log.push(EventLogEntry {
                            kind: EventKind::ToolResult,
                            text: format!("[{}] {} done: {}", icon, name, summary),
                            path: None,
                        });
                    });
                }
                ComposerUpdate::ToolApprovalRequest {
                    name,
                    params,
                    change,
                    reply,
                } => {
                    let pending = PendingApproval {
                        tool_name: name,
                        params,
                        change,
                        reply,
                    };
                    // Stop was clicked while this request was on its way: deny
                    // it rather than ask, so the run still stops.
                    if cancel_token
                        .get_untracked()
                        .is_some_and(|token| token.load(Ordering::Relaxed))
                    {
                        pending.answer(ApprovalResponse::Denied);
                        return;
                    }
                    let path = extract_path_from_params(&pending.tool_name, &pending.params);
                    let display = format_tool_display(&pending.tool_name, &pending.params);
                    event_log.update(|log| {
                        log.push(EventLogEntry {
                            kind: EventKind::ApprovalPending,
                            text: format!("Waiting for approval: {}", display),
                            path: path.clone(),
                        });
                    });
                    pending_keep.set(match &pending.change {
                        Some((before, after)) => {
                            vec![true; phazeai_core::review::hunks(before, after).len()]
                        }
                        None => Vec::new(),
                    });
                    pending_approval.set(Some(pending));
                }
                ComposerUpdate::Done { iterations } => {
                    pending_approval.set(None);
                    event_log.update(|log| {
                        log.push(EventLogEntry {
                            kind: EventKind::Done,
                            text: format!("Completed in {} iterations", iterations),
                            path: None,
                        });
                    });
                    is_running.set(false);
                    state.ai.thinking.set(false);
                    cancel_token.set(None);
                    undoable.set(undoable_runs(&update_checkpoints));
                }
                ComposerUpdate::Err(e) => {
                    pending_approval.set(None);
                    event_log.update(|log| {
                        log.push(EventLogEntry {
                            kind: EventKind::Error,
                            text: format!("Error: {}", e),
                            path: None,
                        });
                    });
                    is_running.set(false);
                    state.ai.thinking.set(false);
                    cancel_token.set(None);
                    undoable.set(undoable_runs(&update_checkpoints));
                }
                ComposerUpdate::McpStatus(msg) | ComposerUpdate::Notice(msg) => {
                    event_log.update(|log| {
                        log.push(EventLogEntry {
                            kind: EventKind::Warning,
                            text: msg.clone(),
                            path: None,
                        });
                        if log.len() > 500 {
                            log.drain(0..log.len() - 500);
                        }
                    });
                    state.workbench.status_toast.set(Some(msg));
                }
                ComposerUpdate::DiffOutput(cards) => {
                    diff_cards.set(cards);
                }
                ComposerUpdate::CallUsage { usage, billed } => {
                    let billed = billed.as_ref().map(|(p, m)| (p, m.as_str()));
                    state.ai.token_meter.update(|m| m.add(billed, &usage));
                }
            }
        }
    });

    // ── Run action ───────────────────────────────────────────────────────────

    // Set to true when Run is clicked in a non-git workspace — shows confirm widget.
    let needs_git_confirm: RwSignal<bool> = create_rw_signal(false);

    let update_tx = Arc::new(update_tx);

    let run_action: Rc<dyn Fn()> = Rc::new({
        let update_tx = update_tx.clone();
        let workspace = state.project.workspace_root;
        // The shared code search (unless the settings turn it off) for the agent's tools.
        let code_search = state.project.code_search_if_enabled();
        let checkpoints = checkpoints.clone();
        move || {
            let task = task_input.get();
            let trimmed = task.trim().to_string();
            if trimmed.is_empty() || is_running.get() {
                return;
            }

            // Clear previous run
            event_log.set(vec![EventLogEntry {
                kind: EventKind::Thinking,
                text: "Starting agent...".to_string(),
                path: None,
            }]);
            diff_cards.set(Vec::new());
            agent_text.set(String::new());
            pending_approval.set(None);
            is_running.set(true);
            state.ai.thinking.set(true);

            let token = Arc::new(AtomicBool::new(false));
            cancel_token.set(Some(token.clone()));

            let tx = (*update_tx).clone();
            let ws = workspace.get_untracked();
            let mode = approval_mode.get_untracked();
            let code_search = code_search.clone();
            let checkpoints = checkpoints.clone();

            std::thread::spawn(move || {
                // The work tree as it was, to tell afterwards what else the
                // run changed (a command it ran, say). None outside git.
                let snapshot = Snapshot::take(&ws);
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        let _ = tx.send(ComposerUpdate::Err(format!("Runtime error: {e}")));
                        return;
                    }
                };

                rt.block_on(async move {
                    // Build LLM client from settings
                    let settings = Settings::load();
                    phazeai_core::tools::command_sandbox::configure(settings.sandbox.clone());
                    let client = match settings.build_llm_client() {
                        Ok(c) => c,
                        Err(e) => {
                            let _ = tx.send(ComposerUpdate::Err(format!("LLM init error: {e}")));
                            return;
                        }
                    };

                    // Build agent with all tools + workspace-aware bash
                    let mut tools = ToolRegistry::default();
                    tools.register(Box::new(BashTool::new(ws.clone())));
                    let mut agent = Agent::new(client)
                        .with_tools(tools)
                        .with_system_prompt(composer_system_prompt(
                            std::path::Path::new(&ws),
                            settings.context_budget(),
                        ))
                        .with_context_budget(settings.context_budget())
                        .with_max_iterations(settings.agent.max_iterations())
                        .with_cancel_token(token)
                        .with_checkpoints(checkpoints.clone());
                    let permissions = Arc::new(settings.permissions(Some(&ws)));
                    for warning in permissions.warnings() {
                        tracing::warn!("permission rules: {warning}");
                    }
                    let ask_rules = permissions.has_ask_rules();
                    agent.set_permissions(permissions);

                    // Let the agent search the workspace's code.
                    if let Some(search) = code_search {
                        agent.register_tool(Box::new(phazeai_core::CodeSearchTool::new(
                            search.clone(),
                        )));
                        agent.register_deferred_tool(Box::new(phazeai_core::BuildIndexTool::new(
                            search,
                        )));
                    }

                    // Connect MCP servers
                    let mcp_configs = phazeai_core::mcp::McpManager::load_config(&ws);
                    if !mcp_configs.is_empty() {
                        let mut mcp_manager = phazeai_core::mcp::McpManager::new();
                        mcp_manager.connect_all(&mcp_configs);
                        agent.register_mcp_tools(Arc::new(std::sync::Mutex::new(mcp_manager)));
                    }

                    // Wire approval function when mode is not AutoAll, or when
                    // an `ask` rule may need to ask even then.
                    if mode != ComposerApprovalMode::AutoAll || ask_rules {
                        agent = agent.with_approval(approval_fn(mode, tx.clone()));
                    }
                    // File writes are shown as a diff to approve.
                    if reviews_writes(mode) {
                        agent = agent.with_diff_hook(diff_hook(tx.clone(), ws.clone()));
                    }

                    let (agent_tx, mut agent_rx) =
                        tokio::sync::mpsc::unbounded_channel::<AgentEvent>();

                    let run_fut = agent.run_with_events(&trimmed, agent_tx);
                    let tx2 = tx.clone();
                    let provider = settings.llm.provider.to_provider_id();
                    let billed = settings.billed_model();
                    let drain_fut = async move {
                        let mut accumulated = String::new();
                        while let Some(event) = agent_rx.recv().await {
                            if let Some((usage, billed)) =
                                metered_call(&event, &provider, billed.as_ref())
                            {
                                let _ = tx2.send(ComposerUpdate::CallUsage { usage, billed });
                                continue;
                            }
                            match event {
                                AgentEvent::Thinking { iteration } => {
                                    let _ = tx2.send(ComposerUpdate::Thinking(iteration));
                                }
                                AgentEvent::TextDelta(text) => {
                                    accumulated.push_str(&text);
                                    let _ =
                                        tx2.send(ComposerUpdate::TextDelta(accumulated.clone()));
                                }
                                AgentEvent::ToolStart { name } => {
                                    // We don't have params here — use empty.
                                    let _ = tx2.send(ComposerUpdate::ToolStart {
                                        name,
                                        params: Value::Null,
                                    });
                                }
                                AgentEvent::ToolResult {
                                    name,
                                    success,
                                    summary,
                                } => {
                                    let _ = tx2.send(ComposerUpdate::ToolResult {
                                        name,
                                        success,
                                        summary,
                                    });
                                }
                                // Sent for every call put to the approval
                                // function, including those it lets through
                                // unasked; it opens the prompt itself when it
                                // needs an answer, so this one shows nothing.
                                AgentEvent::ToolApprovalRequest { .. } => {}
                                AgentEvent::McpReconnected { servers } => {
                                    let msg = if servers.len() == 1 {
                                        format!("MCP server '{}' reconnected", servers[0])
                                    } else {
                                        format!("MCP servers reconnected: {}", servers.join(", "))
                                    };
                                    let _ = tx2.send(ComposerUpdate::McpStatus(msg));
                                }
                                AgentEvent::ContextCompacted {
                                    messages_folded,
                                    tokens_before,
                                    tokens_after,
                                } => {
                                    let _ = tx2.send(ComposerUpdate::Notice(format!(
                                        "Summarised {messages_folded} earlier messages to stay \
                                         within the context budget (~{tokens_before} → \
                                         ~{tokens_after} tokens)"
                                    )));
                                }
                                AgentEvent::ToolResultsCleared {
                                    results,
                                    inputs,
                                    tokens_before,
                                    tokens_after,
                                } => {
                                    let _ = tx2.send(ComposerUpdate::Notice(format!(
                                        "Cleared {} to stay within the context budget \
                                         (~{tokens_before} → ~{tokens_after} tokens)",
                                        phazeai_core::cleared_summary(results, inputs)
                                    )));
                                }
                                // Sent once the changed files are listed,
                                // so Undo can't run before the list shows.
                                AgentEvent::Complete { iterations } => {
                                    return Some(ComposerUpdate::Done { iterations });
                                }
                                AgentEvent::Error(e) => return Some(ComposerUpdate::Err(e)),
                                _ => {}
                            }
                        }
                        None
                    };

                    let (_, finished) = tokio::join!(run_fut, drain_fut);

                    // The files this run changed: what its file tools wrote,
                    // then anything else in the work tree that changed.
                    let written = checkpoints
                        .lock()
                        .map(|c| c.current_changes())
                        .unwrap_or_default();
                    let cards = changed_files(&ws, written, snapshot.as_ref());
                    if !cards.is_empty() {
                        let _ = tx.send(ComposerUpdate::DiffOutput(cards));
                    }
                    if let Some(finished) = finished {
                        let _ = tx.send(finished);
                    }
                });
            });
        }
    });

    // Answer the call the prompt shows (if one is showing) and hide the prompt.
    let answer_pending = move |response: ApprovalResponse| {
        if let Some(pending) = pending_approval.get_untracked() {
            pending.answer(response);
        }
        pending_approval.set(None);
        pending_keep.set(Vec::new());
    };

    let stop_action = move || {
        if let Some(token) = cancel_token.get_untracked() {
            token.store(true, Ordering::Relaxed);
        }
        // Deny the call waiting for approval, if any, so the agent thread can exit.
        answer_pending(ApprovalResponse::Denied);
    };

    // ── UI ───────────────────────────────────────────────────────────────────

    // ── Header bar ───────────────────────────────────────────────────────────
    let header = container(
        h_stack((
            label(|| "COMPOSER".to_string()).style(move |s| {
                let p = theme.get().palette;
                s.font_size(11.0)
                    .font_weight(floem::text::Weight::BOLD)
                    .color(p.text_muted)
                    .flex_grow(1.0)
            }),
            // Approval mode toggle button — cycles through the three modes.
            container(label(move || {
                format!("Mode: {}", approval_mode.get().label())
            }))
            .style(move |s| {
                let p = theme.get().palette;
                let mode = approval_mode.get();
                let bg = match mode {
                    ComposerApprovalMode::AutoAll => p.warning.with_alpha(0.18),
                    ComposerApprovalMode::ApproveDestructive => p.accent.with_alpha(0.18),
                    ComposerApprovalMode::ApproveAll => p.success.with_alpha(0.18),
                };
                let fg = match mode {
                    ComposerApprovalMode::AutoAll => p.warning,
                    ComposerApprovalMode::ApproveDestructive => p.accent,
                    ComposerApprovalMode::ApproveAll => p.success,
                };
                s.padding_horiz(8.0)
                    .padding_vert(3.0)
                    .font_size(10.0)
                    .color(fg)
                    .background(bg)
                    .border(1.0)
                    .border_color(fg.with_alpha(0.4))
                    .border_radius(3.0)
                    .cursor(floem::style::CursorStyle::Pointer)
            })
            .on_click_stop(move |_| {
                approval_mode.update(|m| *m = m.next());
            }),
        ))
        .style(|s| {
            s.width_full()
                .items_center()
                .gap(8.0)
                .padding_horiz(12.0)
                .padding_vert(8.0)
        }),
    )
    .style(move |s| {
        let p = theme.get().palette;
        s.width_full()
            .border_bottom(1.0)
            .border_color(p.glass_border)
    });

    // ── Workspace path bar ────────────────────────────────────────────────────
    let workspace_bar = container(
        h_stack((
            label(|| "CWD:".to_string()).style(move |s| {
                let p = theme.get().palette;
                s.font_size(10.0).color(p.text_muted).min_width(30.0)
            }),
            label(move || state.project.workspace_root.get().display().to_string()).style(
                move |s| {
                    let p = theme.get().palette;
                    s.font_size(10.0)
                        .color(p.text_secondary)
                        .font_family("monospace".to_string())
                },
            ),
        ))
        .style(|s| s.items_center().gap(6.0)),
    )
    .style(move |s| {
        let p = theme.get().palette;
        s.width_full()
            .padding_horiz(12.0)
            .padding_vert(5.0)
            .background(p.bg_deep)
            .border_bottom(1.0)
            .border_color(p.glass_border)
    });

    // ── No-git-repo warning banner ────────────────────────────────────────────
    let no_git_banner = container(
        h_stack((
            label(|| "  No git repo detected".to_string()).style(move |s| {
                let p = theme.get().palette;
                s.font_size(11.0)
                    .color(p.warning)
                    .font_weight(floem::text::Weight::BOLD)
            }),
            label(|| " \u{2014} changes cannot be undone with git".to_string()).style(move |s| {
                let p = theme.get().palette;
                s.font_size(11.0).color(p.warning)
            }),
        ))
        .style(|s| s.items_center()),
    )
    .style(move |s| {
        let p = theme.get().palette;
        let show = !is_git_repo.get();
        s.width_full()
            .padding_horiz(12.0)
            .padding_vert(6.0)
            .background(p.warning.with_alpha(0.10))
            .border_bottom(1.0)
            .border_color(p.warning.with_alpha(0.35))
            .apply_if(!show, |s| s.display(floem::style::Display::None))
    });

    // ── Non-git confirmation widget ───────────────────────────────────────────
    // Shown when Run is clicked in a workspace with no git repo.
    let git_confirm_widget = {
        let run = run_action.clone();
        container(
            v_stack((
                label(|| "Run without git?").style(move |s| {
                    let p = theme.get().palette;
                    s.font_size(12.0)
                        .font_weight(floem::text::Weight::BOLD)
                        .color(p.warning)
                        .margin_bottom(4.0)
                }),
                label(|| "No git repo detected — changes cannot be undone with git restore.")
                    .style(move |s| {
                        let p = theme.get().palette;
                        s.font_size(11.0).color(p.text_secondary).margin_bottom(8.0)
                    }),
                h_stack((
                    phaze_button("Run anyway", ButtonVariant::Primary, theme, move || {
                        needs_git_confirm.set(false);
                        run();
                    }),
                    phaze_button("Cancel", ButtonVariant::Secondary, theme, move || {
                        needs_git_confirm.set(false);
                    }),
                ))
                .style(|s| s.gap(8.0)),
            ))
            .style(|s| s.width_full()),
        )
        .style(move |s| {
            let p = theme.get().palette;
            s.width_full()
                .padding(12.0)
                .background(p.warning.with_alpha(0.10))
                .border_bottom(1.0)
                .border_color(p.warning.with_alpha(0.4))
                .apply_if(!needs_git_confirm.get(), |s| {
                    s.display(floem::style::Display::None)
                })
        })
    };

    // ── Task input ────────────────────────────────────────────────────────────
    let input_area = container(
        v_stack((
            label(|| "Describe your task:".to_string()).style(move |s| {
                let p = theme.get().palette;
                s.font_size(11.0).color(p.text_secondary).margin_bottom(6.0)
            }),
            text_input(task_input)
                .placeholder("e.g. Refactor auth module, add tests, fix the login bug...")
                .style(move |s| {
                    let p = theme.get().palette;
                    s.width_full()
                        .padding(8.0)
                        .font_size(12.0)
                        .background(p.bg_surface)
                        .color(p.text_primary)
                        .border(1.0)
                        .border_color(p.glass_border)
                        .border_radius(4.0)
                }),
            h_stack((
                phaze_button("Run", ButtonVariant::Primary, theme, {
                    let run = run_action.clone();
                    move || {
                        if !is_git_repo.get() {
                            // Intercept: show confirmation widget instead of running directly.
                            needs_git_confirm.set(true);
                        } else {
                            run();
                        }
                    }
                }),
                phaze_button("Stop", ButtonVariant::Secondary, theme, stop_action),
            ))
            .style(|s| s.gap(8.0).margin_top(8.0)),
        ))
        .style(|s| s.width_full()),
    )
    .style(|s| s.padding(12.0).width_full());

    // ── Status indicator ──────────────────────────────────────────────────────
    let status_line = container(label(move || {
        if is_running.get() {
            "Agent is running...".to_string()
        } else if !event_log.get().is_empty() {
            let log = event_log.get();
            if let Some(last) = log.last() {
                last.text.clone()
            } else {
                "Ready".to_string()
            }
        } else {
            "Ready \u{2014} enter a task and click Run".to_string()
        }
    }))
    .style(move |s| {
        let p = theme.get().palette;
        let running = is_running.get();
        s.width_full()
            .padding_horiz(12.0)
            .padding_vert(6.0)
            .font_size(11.0)
            .color(if running { p.accent } else { p.text_muted })
            .background(p.bg_surface)
            .border_bottom(1.0)
            .border_color(p.glass_border)
    });

    // ── Pending approval widget ───────────────────────────────────────────────
    // This block is visible only while the agent waits for an approval decision.
    let approval_widget = container(
        v_stack((
            // Description
            label(move || {
                if let Some(pa) = pending_approval.get() {
                    if pa.change.is_some() {
                        return format!(
                            "Review change: {}",
                            extract_path_from_params("write_file", &pa.params).unwrap_or_default()
                        );
                    }
                    format!(
                        "Allow tool: {}   {}",
                        pa.tool_name,
                        extract_path_from_params(&pa.tool_name, &pa.params)
                            .map(|p| format!("({p})"))
                            .unwrap_or_default()
                    )
                } else {
                    String::new()
                }
            })
            .style(move |s| {
                let p = theme.get().palette;
                s.font_size(11.0)
                    .color(p.warning)
                    .font_weight(floem::text::Weight::BOLD)
                    .margin_bottom(6.0)
            }),
            // The change a file write would make, when the prompt is one:
            // each hunk under a header whose button keeps or undoes it.
            scroll(
                dyn_stack(
                    move || {
                        pending_approval
                            .get()
                            .and_then(|pa| pa.change)
                            .map(|(before, after)| diff_view_rows(&before, &after))
                            .unwrap_or_default()
                    },
                    |row: &DiffViewRow| row.key(),
                    move |row: DiffViewRow| match row {
                        DiffViewRow::Header { hunk, total } => {
                            let kept =
                                move || pending_keep.get().get(hunk).copied().unwrap_or(true);
                            h_stack((
                                label(move || {
                                    let state = if kept() { "kept" } else { "undone" };
                                    format!("Change {} of {total} \u{b7} {state}", hunk + 1)
                                })
                                .style(move |s| {
                                    s.font_size(11.0)
                                        .color(theme.get().palette.text_muted)
                                        .flex_grow(1.0)
                                }),
                                label(move || if kept() { "Undo" } else { "Keep" })
                                    .style(move |s| {
                                        let p = theme.get().palette;
                                        s.font_size(11.0)
                                            .color(p.accent)
                                            .padding_horiz(8.0)
                                            .padding_vert(1.0)
                                            .border(1.0)
                                            .border_color(p.glass_border)
                                            .border_radius(4.0)
                                            .cursor(floem::style::CursorStyle::Pointer)
                                    })
                                    .on_click_stop(move |_| {
                                        pending_keep.update(|keep| {
                                            if let Some(k) = keep.get_mut(hunk) {
                                                *k = !*k;
                                            }
                                        });
                                    }),
                            ))
                            .style(move |s| {
                                let p = theme.get().palette;
                                s.items_center()
                                    .width_full()
                                    .padding_horiz(6.0)
                                    .padding_vert(3.0)
                                    .margin_top(4.0)
                                    .background(p.bg_elevated)
                            })
                            .into_any()
                        }
                        DiffViewRow::Line {
                            tag, text, hunk, ..
                        } => {
                            // An undone hunk is shown faded: it will not be written.
                            let undone = move || {
                                hunk.is_some_and(|h| {
                                    !pending_keep.get().get(h).copied().unwrap_or(true)
                                })
                            };
                            let shown = format!("{tag} {}", text.trim_end_matches(['\n', '\r']));
                            label(move || shown.clone())
                                .style(move |s| {
                                    let p = theme.get().palette;
                                    let (color, bg) = match tag {
                                        _ if undone() => {
                                            (p.text_muted, floem::peniko::Color::TRANSPARENT)
                                        }
                                        '-' => (p.error, p.error.with_alpha(0.10)),
                                        '+' => (p.success, p.success.with_alpha(0.10)),
                                        _ => (p.text_muted, floem::peniko::Color::TRANSPARENT),
                                    };
                                    s.font_size(11.0)
                                        .font_family("monospace".to_string())
                                        .color(color)
                                        .background(bg)
                                        .width_full()
                                        .min_width(0.0)
                                })
                                .into_any()
                        }
                    },
                )
                .style(|s| s.flex_col().width_full()),
            )
            .style(move |s| {
                let p = theme.get().palette;
                let has_diff = pending_approval.get().is_some_and(|pa| pa.change.is_some());
                s.width_full()
                    .max_height(260.0)
                    .margin_bottom(8.0)
                    .background(p.bg_base)
                    .border(1.0)
                    .border_color(p.glass_border)
                    .apply_if(!has_diff, |s| s.display(floem::style::Display::None))
            }),
            // Allow / Deny buttons. For a file write, Allow writes the
            // hunks still kept: all of them unless some were undone.
            h_stack((
                phaze_button("Allow", ButtonVariant::Primary, theme, move || {
                    answer_pending(allow_answer(&pending_keep.get_untracked()))
                }),
                phaze_button("Deny", ButtonVariant::Danger, theme, move || {
                    answer_pending(ApprovalResponse::Denied)
                }),
                label(move || {
                    let keep = pending_keep.get();
                    let kept = keep.iter().filter(|k| **k).count();
                    match (kept, keep.len()) {
                        (_, 0) => String::new(),
                        (k, n) if k == n => String::new(),
                        (0, _) => "Allow writes nothing: every change is undone".to_string(),
                        (k, n) => format!("Allow writes {k} of {n} changes"),
                    }
                })
                .style(move |s| s.font_size(11.0).color(theme.get().palette.text_muted)),
            ))
            .style(|s| s.gap(8.0).items_center()),
        ))
        .style(|s| s.width_full()),
    )
    .style(move |s| {
        let p = theme.get().palette;
        let visible = pending_approval.get().is_some();
        s.width_full()
            .padding(12.0)
            .background(p.warning.with_alpha(0.08))
            .border_bottom(1.0)
            .border_color(p.warning.with_alpha(0.4))
            .apply_if(!visible, |s| s.display(floem::style::Display::None))
    });

    // ── Event log ─────────────────────────────────────────────────────────────
    let event_log_view = scroll(
        dyn_stack(
            move || {
                let log = safe_get(event_log, Vec::new());
                (0..log.len()).collect::<Vec<_>>()
            },
            |idx| *idx,
            move |idx| {
                let log = event_log.get_untracked();
                let entry = log.get(idx).cloned().unwrap_or(EventLogEntry {
                    kind: EventKind::Text,
                    text: String::new(),
                    path: None,
                });
                let kind = entry.kind.clone();
                let text = entry.text.clone();
                let path_opt = entry.path.clone();

                // Two-part row: main label + optional path label.
                let path_label = container(label(move || path_opt.clone().unwrap_or_default()))
                    .style(move |s| {
                        let p = theme.get().palette;
                        let has_path = entry.path.is_some();
                        s.font_size(10.0)
                            .color(p.text_muted)
                            .font_family("monospace".to_string())
                            .margin_left(8.0)
                            .apply_if(!has_path, |s| s.display(floem::style::Display::None))
                    });

                container(
                    h_stack((
                        label(move || text.clone()).style(move |s| {
                            let p = theme.get().palette;
                            let color = match &kind {
                                EventKind::Thinking => p.text_muted,
                                EventKind::Text => p.text_primary,
                                EventKind::ToolStart => p.accent,
                                EventKind::ToolResult => p.success,
                                EventKind::ApprovalPending => p.warning,
                                EventKind::Done => p.success,
                                EventKind::Error => p.error,
                                EventKind::Diff => p.text_secondary,
                                EventKind::Warning => p.warning,
                            };
                            s.font_size(11.0)
                                .color(color)
                                .font_family("monospace".to_string())
                        }),
                        path_label,
                    ))
                    .style(|s| s.items_center().width_full()),
                )
                .style(move |s| s.width_full().padding_horiz(12.0).padding_vert(3.0))
            },
        )
        .style(|s| s.flex_col().width_full()),
    )
    .style(|s| s.width_full().flex_grow(1.0).min_height(0.0));

    // ── Agent response text ────────────────────────────────────────────────────
    let response_view = container(
        scroll(
            label(move || {
                let text = agent_text.get();
                if text.is_empty() {
                    String::new()
                } else {
                    text
                }
            })
            .style(move |s| {
                let p = theme.get().palette;
                s.width_full()
                    .padding(10.0)
                    .font_size(12.0)
                    .color(p.text_primary)
                    .font_family("monospace".to_string())
            }),
        )
        .style(|s| {
            s.width_full()
                .max_height(phazeai_core::constants::ui::MAX_DROPDOWN_HEIGHT)
        }),
    )
    .style(move |s| {
        let p = theme.get().palette;
        let has_text = !agent_text.get().is_empty();
        s.width_full()
            .border_top(1.0)
            .border_color(p.glass_border)
            .apply_if(!has_text, |s| s.display(floem::style::Display::None))
    });

    // ── Diff cards ─────────────────────────────────────────────────────────────
    let diff_section = scroll(
        dyn_stack(
            move || {
                let cards = safe_get(diff_cards, Vec::new());
                (0..cards.len()).collect::<Vec<_>>()
            },
            |idx| *idx,
            move |idx| {
                let cards = diff_cards.get_untracked();
                let card = cards.get(idx).cloned().unwrap_or(DiffCard {
                    file: String::new(),
                    note: None,
                    diff: String::new(),
                });
                let file = card.file.clone();
                let diff = card.diff.clone();
                let note = card.note.clone();
                let has_note = note.is_some();
                let expanded = create_rw_signal(true);

                let file_row = container(
                    h_stack((
                        label(move || {
                            if expanded.get() {
                                "v ".to_string()
                            } else {
                                "> ".to_string()
                            }
                        })
                        .style(move |s| {
                            let p = theme.get().palette;
                            s.font_size(10.0).color(p.text_muted).min_width(14.0)
                        }),
                        label(move || file.clone()).style(move |s| {
                            let p = theme.get().palette;
                            s.font_size(11.0)
                                .font_weight(floem::text::Weight::BOLD)
                                .color(p.accent)
                        }),
                    ))
                    .style(|s| s.items_center()),
                )
                .style(move |s| {
                    let p = theme.get().palette;
                    s.width_full()
                        .padding(8.0)
                        .cursor(floem::style::CursorStyle::Pointer)
                        .background(p.bg_surface)
                        .border_bottom(1.0)
                        .border_color(p.glass_border)
                })
                .on_click_stop(move |_| {
                    expanded.update(|e| *e = !*e);
                });

                let diff_content = container(label(move || diff.clone()).style(move |s| {
                    let p = theme.get().palette;
                    s.width_full()
                        .padding(8.0)
                        .font_size(11.0)
                        .color(p.text_secondary)
                        .font_family("monospace".to_string())
                }))
                .style(move |s| {
                    let p = theme.get().palette;
                    s.width_full()
                        .background(p.bg_deep)
                        .apply_if(!expanded.get(), |s| s.display(floem::style::Display::None))
                });

                let note_row = label(move || note.clone().unwrap_or_default()).style(move |s| {
                    let p = theme.get().palette;
                    s.width_full()
                        .padding_horiz(8.0)
                        .padding_vert(4.0)
                        .font_size(11.0)
                        .color(p.warning)
                        .background(p.bg_surface)
                        .apply_if(!has_note, |s| s.display(floem::style::Display::None))
                });

                container(v_stack((file_row, note_row, diff_content)).style(|s| s.width_full()))
                    .style(move |s| s.width_full().margin_bottom(2.0))
            },
        )
        .style(|s| s.flex_col().width_full()),
    )
    .style(move |s| {
        let has_diffs = !diff_cards.get().is_empty();
        s.width_full()
            .max_height(phazeai_core::constants::ui::MAX_DIFF_HEIGHT)
            .apply_if(!has_diffs, |s| s.display(floem::style::Display::None))
    });

    // "Undo last run" puts back what the latest run with edits wrote through
    // the agent's file tools, except files changed since.
    let undo_action = {
        let checkpoints = checkpoints.clone();
        move || {
            if is_running.get_untracked() {
                return;
            }
            let Ok(mut cp) = checkpoints.lock() else {
                return;
            };
            if let Some(report) = cp.undo_last() {
                let summary = report.summary();
                event_log.update(|log| {
                    log.push(EventLogEntry {
                        kind: EventKind::Done,
                        text: summary.clone(),
                        path: None,
                    });
                });
                crate::app::show_toast(state.workbench.status_toast, summary);
                diff_cards.set(Vec::new());
            }
            undoable.set(cp.undoable());
        }
    };
    let undo_button = container(phaze_button(
        "Undo last run",
        ButtonVariant::Secondary,
        theme,
        undo_action,
    ))
    .style(move |s| {
        let shown = undoable.get() > 0 && !is_running.get();
        s.apply_if(!shown, |s| s.display(floem::style::Display::None))
    });
    let diff_header = h_stack((
        label(move || {
            let n = diff_cards.get().len();
            match n {
                0 => String::new(),
                1 => "Changed 1 file".to_string(),
                n => format!("Changed {n} files"),
            }
        })
        .style(|s| s.flex_grow(1.0)),
        undo_button,
    ))
    .style(move |s| {
        let p = theme.get().palette;
        let shown = !diff_cards.get().is_empty() || (undoable.get() > 0 && !is_running.get());
        s.items_center()
            .width_full()
            .padding_horiz(12.0)
            .padding_vert(6.0)
            .font_size(11.0)
            .font_weight(floem::text::Weight::BOLD)
            .color(p.text_muted)
            .border_top(1.0)
            .border_color(p.glass_border)
            .apply_if(!shown, |s| s.display(floem::style::Display::None))
    });

    // ── Assemble ──────────────────────────────────────────────────────────────
    container(
        v_stack((
            header,
            workspace_bar,
            no_git_banner,
            git_confirm_widget,
            input_area,
            status_line,
            approval_widget,
            event_log_view,
            response_view,
            diff_header,
            diff_section,
        ))
        .style(|s| s.flex_col().width_full().height_full()),
    )
    .style(move |s| {
        let t = theme.get();
        s.width_full()
            .height_full()
            .background(t.palette.bg_base)
            .color(t.palette.text_primary)
            .font_size(13.0)
    })
}

// ── Helpers ──────────────────────────────────────────────────────────────────

/// The Composer agent's system prompt: the one the CLI agent gets for the
/// same folder (`SystemPromptBuilder`): the agent's core instructions, the
/// folder and its kind of project, the project's rules (`AGENTS.md`,
/// `CLAUDE.md` and the like) within their share of `context_budget`, and the
/// git state last, where it doesn't spoil the provider's prompt cache.
fn composer_system_prompt(workspace: &std::path::Path, context_budget: usize) -> String {
    let (branch, dirty_files) = collect_git_info(workspace);
    SystemPromptBuilder::new()
        .with_context_budget(context_budget)
        .with_project_root(workspace.to_path_buf())
        .load_project_instructions()
        .with_git_info(branch, dirty_files)
        .build()
}

/// Extract a file path from tool parameters for prominent display.
fn extract_path_from_params(tool_name: &str, params: &Value) -> Option<String> {
    match tool_name {
        "read_file" | "write_file" | "edit_file" | "delete_path" | "copy_path" | "move_path"
        | "open" => params
            .get("path")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        "bash" => params.get("command").and_then(|v| v.as_str()).map(|cmd| {
            // Show a truncated version of the command as the "path".
            let trimmed = cmd.trim();
            if trimmed.len() > 80 {
                format!("{}...", &trimmed[..80])
            } else {
                trimmed.to_string()
            }
        }),
        "grep" => params
            .get("path")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        "glob" | "list_files" | "find_path" => params
            .get("path")
            .or_else(|| params.get("pattern"))
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        _ => None,
    }
}

/// Build a concise, readable one-line description of a tool invocation.
fn format_tool_display(tool_name: &str, params: &Value) -> String {
    match tool_name {
        "read_file" => {
            let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            format!("read_file  {}", path)
        }
        "write_file" => {
            let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            format!("write_file  {}", path)
        }
        "edit_file" => {
            let path = params.get("path").and_then(|v| v.as_str()).unwrap_or("?");
            format!("edit_file  {}", path)
        }
        "bash" => {
            let cmd = params
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let short = if cmd.len() > 60 {
                format!("{}...", &cmd[..60])
            } else {
                cmd.to_string()
            };
            format!("bash  {}", short)
        }
        "grep" => {
            let pat = params
                .get("pattern")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            format!("grep  {}", pat)
        }
        "glob" => {
            let pat = params
                .get("pattern")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            format!("glob  {}", pat)
        }
        "list_files" => {
            let path = params.get("path").and_then(|v| v.as_str()).unwrap_or(".");
            format!("list_files  {}", path)
        }
        _ => tool_name.to_string(),
    }
}

type SharedCheckpoints = Arc<Mutex<Checkpoints>>;

/// How many runs "Undo last run" can still undo.
fn undoable_runs(checkpoints: &SharedCheckpoints) -> usize {
    checkpoints.lock().map_or(0, |c| c.undoable())
}

/// What Allow answers for a file write with `keep` (one entry per hunk):
/// the whole change, or only the hunks still kept.
fn allow_answer(keep: &[bool]) -> ApprovalResponse {
    if keep.iter().all(|k| *k) {
        ApprovalResponse::Approved
    } else {
        ApprovalResponse::Keep(keep.to_vec())
    }
}

/// Shown on a file the AI wrote that changed again after it did.
const CHANGED_AGAIN: &str = "Changed again after the AI wrote it. Undo leaves this file as it is.";
/// Shown on a file that changed during the run outside the AI's file edits.
const NOT_BY_FILE_TOOLS: &str =
    "Changed outside the AI's file edits (by a command it ran, or by you). Undo doesn't cover it.";

/// The files a run changed, for the list under it: first each file the
/// agent's file tools wrote (`written`, what Undo puts back), then any other
/// file in the work tree that changed while the run went on, a command's
/// output say (`snapshot`: the work tree before the run; without one, as
/// outside git, only the tools' writes are known). Files that were already
/// changed before the run and left alone are not listed.
fn changed_files(ws: &Path, written: Vec<RunChange>, snapshot: Option<&Snapshot>) -> Vec<DiffCard> {
    let mut cards = Vec::new();
    let mut listed = HashSet::new();
    for change in written {
        listed.insert(file_key(&change.path));
        let now = std::fs::read(&change.path).ok();
        let note = (now.as_deref() != Some(change.after.as_slice())).then(|| CHANGED_AGAIN.into());
        cards.push(DiffCard {
            file: shown_path(ws, &change.path),
            note,
            diff: change_text(change.before.as_deref(), now.as_deref()),
        });
    }
    for change in snapshot.map(Snapshot::changes).unwrap_or_default() {
        if listed.contains(&file_key(&change.path)) {
            continue;
        }
        let diff = match (&change.before, &change.after) {
            (Content::NotKept, _) | (_, Content::NotKept) => "(too large to show)".to_string(),
            (before, after) => change_text(before.bytes(), after.bytes()),
        };
        cards.push(DiffCard {
            file: shown_path(ws, &change.path),
            note: Some(NOT_BY_FILE_TOOLS.into()),
            diff,
        });
    }
    cards
}

/// `path` as one file whatever way it was spelled: resolved through links
/// (its folder, when the file itself is gone).
fn file_key(path: &Path) -> PathBuf {
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    match (path.parent().map(Path::canonicalize), path.file_name()) {
        (Some(Ok(dir)), Some(name)) => dir.join(name),
        _ => path.to_path_buf(),
    }
}

/// `path` as the panel shows it: relative to the workspace when inside it.
fn shown_path(ws: &Path, path: &Path) -> String {
    let real_ws = ws.canonicalize().unwrap_or_else(|_| ws.to_path_buf());
    path.strip_prefix(ws)
        .map(Path::to_path_buf)
        .or_else(|_| file_key(path).strip_prefix(&real_ws).map(Path::to_path_buf))
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::ComposerApprovalMode::{ApproveAll, ApproveDestructive, AutoAll};
    use super::{
        approval_fn, composer_system_prompt, ApprovalResponse, ComposerUpdate, PendingApproval,
    };
    use serde_json::json;
    use std::sync::mpsc::{sync_channel, Receiver};
    use std::time::Duration;

    /// The next prompt the panel would show, as its update effect builds it.
    #[track_caller]
    fn next_prompt(shown: &Receiver<ComposerUpdate>) -> PendingApproval {
        match shown.recv_timeout(Duration::from_secs(10)) {
            Ok(ComposerUpdate::ToolApprovalRequest {
                name,
                params,
                change,
                reply,
            }) => PendingApproval {
                tool_name: name,
                params,
                change,
                reply,
            },
            other => panic!("expected a prompt, got {other:?}"),
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_click_answers_only_the_call_its_prompt_shows() {
        let (updates, shown) = sync_channel(16);
        let approve = approval_fn(ApproveDestructive, updates);

        // A read-only call runs unasked and shows no prompt to click.
        assert!(approve("read_file".into(), json!({"path": "src/main.rs"})).await);
        assert!(
            shown.try_recv().is_err(),
            "prompt shown for a call that ran"
        );

        // A write waits for the answer to its own prompt.
        let write = json!({"command": "touch notes.txt"});
        let write = tokio::spawn(approve("bash".into(), write));
        let write_prompt = next_prompt(&shown);
        assert_eq!(write_prompt.tool_name, "bash");
        write_prompt.answer(ApprovalResponse::Denied);
        assert!(!write.await.unwrap(), "Deny let the write run");

        // Allow clicked on that prompt afterwards (still on screen, or clicked
        // twice) must not answer the next call: that one waits for its own.
        // (A file tool's write is asked about by the diff hook instead.)
        write_prompt.answer(ApprovalResponse::Approved);
        let remove = json!({"command": "rm -rf target"});
        let remove = tokio::spawn(approve("bash".into(), remove));
        let remove_prompt = next_prompt(&shown);
        assert_eq!(remove_prompt.tool_name, "bash");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !remove.is_finished(),
            "a click on the touch prompt answered the rm call"
        );
        remove_prompt.answer(ApprovalResponse::Approved);
        assert!(remove.await.unwrap());

        // "Approve all" puts the read-only call to the user as well.
        let (updates, shown) = sync_channel(16);
        let approve = approval_fn(ApproveAll, updates);
        let read = tokio::spawn(approve("read_file".into(), json!({"path": "src/main.rs"})));
        next_prompt(&shown).answer(ApprovalResponse::Approved);
        assert!(read.await.unwrap());
    }

    #[test]
    fn each_approval_mode_asks_for_what_its_label_says() {
        let read = ("read_file", json!({"path": "src/main.rs"}));
        let search = ("code_search", json!({"query": "parse config"}));
        let list = ("bash", json!({"command": "ls"}));
        let write = ("write_file", json!({"path": "src/main.rs", "content": "x"}));
        let remove = ("bash", json!({"command": "rm -rf target"}));
        let mcp = ("mcp__files__read_text_file", json!({"path": "notes.md"}));
        let calls = [&read, &search, &list, &write, &remove, &mcp];

        // "Approve all": every call, read-only ones included.
        for (tool, params) in calls {
            assert!(
                ApproveAll.needs_approval(tool, params),
                "Approve all ran {tool} {params} unasked"
            );
        }

        // "Approve destructive": read-only calls run unasked, the rest wait.
        for (tool, params) in [&read, &search, &list] {
            assert!(
                !ApproveDestructive.needs_approval(tool, params),
                "{tool} {params}"
            );
        }
        for (tool, params) in [&write, &remove, &mcp] {
            assert!(
                ApproveDestructive.needs_approval(tool, params),
                "{tool} {params}"
            );
        }

        // "Auto-approve all": never asks.
        for (tool, params) in calls {
            assert!(!AutoAll.needs_approval(tool, params), "{tool} {params}");
        }
    }

    #[test]
    fn the_composer_agent_gets_the_core_prompt_and_the_projects_rules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(root.join("AGENTS.md"), "Keep functions short.\n").unwrap();

        let prompt = composer_system_prompt(&root, 200_000);
        assert!(
            prompt.starts_with("You are PhazeAI, a coding agent"),
            "{prompt}"
        );
        assert!(prompt.contains(&format!("- Working directory: {}\n", root.display())));
        assert!(prompt.contains("- Project type: Rust\n"), "{prompt}");
        assert!(
            prompt.ends_with("## Project-Specific Instructions\nKeep functions short.\n"),
            "{prompt}"
        );

        // A long rules file is held to its share of a small model's budget.
        let long: String = (0..2_000)
            .map(|i| format!("Rule {i:04}: be careful.\n"))
            .collect();
        std::fs::write(root.join("AGENTS.md"), &long).unwrap();
        let budget = 4_096;
        let small = composer_system_prompt(&root, budget);
        let rules = &small[small.find("## Project-Specific Instructions").unwrap()..];
        assert!(
            rules.len() <= phazeai_core::context::system_prompt::instructions_allowance(budget),
            "{} bytes",
            rules.len()
        );
        assert!(rules.contains("Rule 0000: be careful."));
        assert!(!rules.contains("Rule 1999"));
    }

    /// Outside "Auto-approve all", a file tool's write is not asked about
    /// blind: the approval lets it through to the diff hook, which shows the
    /// change and writes only on Allow.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn file_writes_are_reviewed_as_a_diff_not_asked_blind() {
        use phazeai_core::agent::DiffAnswer;
        let (updates, shown) = sync_channel(16);
        for mode in [ApproveDestructive, ApproveAll] {
            let approve = approval_fn(mode, updates.clone());
            for tool in ["write_file", "edit_file"] {
                let params = json!({"path": "src/lib.rs", "content": "x"});
                assert!(approve(tool.into(), params).await, "{tool} in {mode:?}");
                assert!(shown.try_recv().is_err(), "blind prompt for {tool}");
            }
        }

        let hook = super::diff_hook(updates, "/work".into());
        let before = "fn a() {}\nlet x = a + b;\n".to_string();
        let after = "fn a() {}\nlet x = a * b;\n".to_string();
        let review = tokio::spawn(hook(
            "/work/src/lib.rs".into(),
            before.clone(),
            after.clone(),
        ));
        let prompt = next_prompt(&shown);
        assert_eq!(prompt.params["path"], "src/lib.rs");
        assert_eq!(
            prompt.change,
            Some((before.clone(), after.clone())),
            "a write's prompt shows its change"
        );
        prompt.answer(ApprovalResponse::Approved);
        assert_eq!(review.await.unwrap(), DiffAnswer::Approve);

        let review = tokio::spawn(hook("src/lib.rs".into(), before, after));
        next_prompt(&shown).answer(ApprovalResponse::Denied);
        assert_eq!(review.await.unwrap(), DiffAnswer::Reject);
    }

    /// Undoing some hunks of a write and clicking Allow writes only the
    /// hunks still kept.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn allow_writes_only_the_hunks_still_kept() {
        use phazeai_core::agent::DiffAnswer;
        assert!(matches!(
            super::allow_answer(&[true, true]),
            ApprovalResponse::Approved
        ));
        assert!(matches!(
            super::allow_answer(&[]),
            ApprovalResponse::Approved
        ));
        assert!(matches!(
            super::allow_answer(&[true, false]),
            ApprovalResponse::Keep(ref k) if k == &[true, false]
        ));

        let (updates, shown) = sync_channel(16);
        let hook = super::diff_hook(updates, "/work".into());
        let before: String = (1..=20).map(|n| format!("line {n}\n")).collect();
        let after = before
            .replace("line 2\n", "line two\n")
            .replace("line 18\n", "line eighteen\n");
        let review = tokio::spawn(hook("/work/a.txt".into(), before.clone(), after.clone()));
        let prompt = next_prompt(&shown);
        let (b, a) = prompt.change.clone().unwrap();
        // The panel keeps one entry per hunk the review shows.
        assert_eq!(phazeai_core::review::hunks(&b, &a).len(), 2);
        prompt.answer(super::allow_answer(&[false, true]));
        assert_eq!(review.await.unwrap(), DiffAnswer::Keep(vec![false, true]));
        // What the agent then writes: the second hunk only.
        assert_eq!(
            phazeai_core::review::apply(&before, &after, &[false, true]),
            before.replace("line 18\n", "line eighteen\n")
        );
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(dir)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    /// The list under a run names exactly what it changed: what its file
    /// tools wrote, then what else changed (a command's output), and not the
    /// changes that were there before it started.
    #[test]
    fn the_change_list_is_what_the_run_changed_and_says_what_undo_covers() {
        use phazeai_core::{Checkpoints, RunChange};
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        git(&root, &["init", "-q"]);
        std::fs::create_dir(root.join("src")).unwrap();
        for (name, text) in [
            ("src/a.rs", "a\n"),
            ("src/b.rs", "b\n"),
            ("notes.md", "n\n"),
        ] {
            std::fs::write(root.join(name), text).unwrap();
        }
        git(&root, &["add", "-A"]);
        git(&root, &["commit", "-q", "-m", "init"]);
        // Uncommitted before the run: not the run's doing.
        std::fs::write(root.join("notes.md"), "n, mine\n").unwrap();

        let snapshot = phazeai_core::git::Snapshot::take(&root).unwrap();
        let mut checkpoints = Checkpoints::new();
        checkpoints.begin_run("tidy up");
        // The run's file tools write a.rs and create c.rs ...
        std::fs::write(root.join("src/a.rs"), "a2\n").unwrap();
        checkpoints.record(&root.join("src/a.rs"), Some(b"a\n"), b"a2\n");
        std::fs::write(root.join("src/c.rs"), "c\n").unwrap();
        checkpoints.record(&root.join("src/c.rs"), None, b"c\n");
        // ... and a command formats c.rs again and deletes b.rs.
        std::fs::write(root.join("src/c.rs"), "c // formatted\n").unwrap();
        std::fs::remove_file(root.join("src/b.rs")).unwrap();

        let written: Vec<RunChange> = checkpoints.current_changes();
        let cards = super::changed_files(&root, written, Some(&snapshot));
        let files: Vec<&str> = cards.iter().map(|c| c.file.as_str()).collect();
        assert_eq!(files, ["src/a.rs", "src/c.rs", "src/b.rs"]);
        assert_eq!(cards[0].note, None);
        assert_eq!(cards[0].diff, "- a\n+ a2");
        assert_eq!(cards[1].note.as_deref(), Some(super::CHANGED_AGAIN));
        assert_eq!(cards[1].diff, "(new file)\n+ c // formatted");
        assert_eq!(cards[2].note.as_deref(), Some(super::NOT_BY_FILE_TOOLS));
        assert_eq!(cards[2].diff, "(deleted)\n- b");

        // Outside git only the file tools' writes are known.
        let cards = super::changed_files(&root, checkpoints.current_changes(), None);
        assert_eq!(cards.len(), 2);

        // Undo puts back a.rs; c.rs changed since, so it stays.
        let report = checkpoints.undo_last().unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("src/a.rs")).unwrap(),
            "a\n"
        );
        assert_eq!(report.kept, [root.join("src/c.rs")]);
    }
}
