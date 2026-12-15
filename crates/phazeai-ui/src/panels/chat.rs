use super::diff_review::{diff_view_rows, DiffViewRow};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use floem::{
    event::{Event, EventListener},
    ext_event::create_signal_from_channel,
    keyboard::Key,
    reactive::{create_effect, create_rw_signal, RwSignal, SignalGet, SignalUpdate},
    views::{container, dyn_container, dyn_stack, label, scroll, stack, text_input, Decorators},
    IntoView,
};
use phazeai_core::context::system_prompt::{
    collect_git_info, fit_instructions, instructions_allowance, project_instructions, Instructions,
    SystemPromptBuilder, INSTRUCTIONS_TITLE,
};
use phazeai_core::permissions::rule_says_ask;
use phazeai_core::tools::{ToolApprovalManager, ToolPermission};
use phazeai_core::{
    discover_skills, find_skill, skills_menu_block, Agent, AgentEvent, ApprovalFn, BuildIndexTool,
    Checkpoints, CodeSearch, CodeSearchTool, ConversationHistory, ConversationMetadata,
    ConversationStore, DiffAnswer, DiffHookFn, SavedConversation, SavedMessage, Settings, Skill,
};

use super::chat_find::ScrollWhenCurrent;
use crate::{
    components::icon::{icons, phaze_icon},
    theme::PhazeTheme,
    util::safe_get,
};

// ── AI Mode ───────────────────────────────────────────────────────────────────

/// Selects the conversational role / system-prompt variant used when sending
/// a message to the AI. Previously this lived in the now-removed `ai_panel`;
/// it has been merged here so there is a single AI surface in the IDE.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AiMode {
    Chat,
    Ask,
    Debug,
    Plan,
    Edit,
}

impl AiMode {
    pub fn label(self) -> &'static str {
        match self {
            AiMode::Chat => "Chat",
            AiMode::Ask => "Ask",
            AiMode::Debug => "Debug",
            AiMode::Plan => "Plan",
            AiMode::Edit => "Edit",
        }
    }

    /// Plan and Ask may only read: the agent refuses any call that would
    /// change something (see `Agent::with_read_only`).
    pub fn is_read_only(self) -> bool {
        matches!(self, AiMode::Plan | AiMode::Ask)
    }

    /// Returns a brief system-prompt prefix injected before the user message.
    /// Empty string for the default Chat mode so no prefix is added.
    pub fn system_hint(self) -> &'static str {
        match self {
            AiMode::Chat => "",
            AiMode::Ask => "Answer concisely and precisely. No extra prose.\n\n",
            AiMode::Debug => "You are a debugging expert. Focus on root causes and fixes.\n\n",
            AiMode::Plan => {
                "You are a software architect in Plan mode. Read the code you need (you can \
                 read but not change anything here), then reply with a clear, numbered, \
                 step-by-step plan. The user carries it out with Run plan.\n\n"
            }
            AiMode::Edit => "You are a code editor. Produce only code changes, no commentary.\n\n",
        }
    }
}

// ── Chat Types ────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub enum ChatRole {
    User,
    Assistant,
    Tool,
}

#[derive(Clone, Debug)]
pub struct ChatMessage {
    pub role: ChatRole,
    /// Display content. For the streaming assistant message this is updated live.
    pub content: String,
    /// True while AI is still generating this message.
    pub loading: bool,
    pub is_error: bool,
}

/// What a tool row says while its tool runs.
fn running_label(name: &str) -> String {
    format!("Running tool: {name}...")
}

/// Add a running row for a tool. It goes above the reply still being
/// written, so that reply stays the last message: the text the model writes
/// after its tools, and the end of the run, update the last message.
fn push_tool_start(list: &mut Vec<ChatMessage>, name: &str) {
    let row = ChatMessage {
        role: ChatRole::Tool,
        content: running_label(name),
        loading: true,
        is_error: false,
    };
    match list.last() {
        Some(last) if last.role == ChatRole::Assistant && last.loading => {
            let at = list.len() - 1;
            list.insert(at, row);
        }
        _ => list.push(row),
    }
}

/// Mark a tool's row done. Tools of one round run together and may finish
/// in any order, so this finds the oldest running row of the same tool
/// rather than the last row.
fn apply_tool_result(list: &mut [ChatMessage], name: &str, summary: &str) {
    let running = running_label(name);
    if let Some(row) = list
        .iter_mut()
        .find(|m| m.role == ChatRole::Tool && m.loading && m.content == running)
    {
        row.content = format!("{name}: {}", super::chat_markdown::tool_summary(summary));
        row.loading = false;
    }
}

/// At the end of a run (done, failed or stopped) no tool is running any
/// more, so no row may still say it is.
fn settle_tool_rows(list: &mut [ChatMessage]) {
    for row in list
        .iter_mut()
        .filter(|m| m.role == ChatRole::Tool && m.loading)
    {
        row.loading = false;
        if let Some(name) = row
            .content
            .strip_prefix("Running tool: ")
            .and_then(|r| r.strip_suffix("..."))
        {
            row.content = format!("{name}: did not finish");
        }
    }
}

/// A model's reply as Markdown blocks (see `chat_markdown`): code in a
/// monospace box, headings bold, paragraphs and lists as wrapped text.
/// A paragraph or heading with its inline marks drawn: `code` in a
/// monospace face and its own colour, **bold** heavier and brighter. Wraps
/// to the width it is given.
fn inline_text(
    text: String,
    size: f32,
    heading: bool,
    theme: RwSignal<PhazeTheme>,
) -> impl IntoView {
    use super::chat_markdown::{spans, SpanKind};
    use floem::text::{Attrs, AttrsList, FamilyOwned, LineHeightValue, TextLayout, Weight};
    floem::views::rich_text(move || {
        let p = theme.get().palette;
        let base = Attrs::new()
            .font_size(size)
            .line_height(LineHeightValue::Normal(1.55))
            .weight(if heading {
                Weight::BOLD
            } else {
                Weight::NORMAL
            })
            .color(if heading {
                p.text_primary
            } else {
                p.text_secondary
            });
        let mono = [FamilyOwned::Monospace];
        let mut list = AttrsList::new(base.clone());
        let mut joined = String::new();
        for (kind, piece) in spans(&text) {
            let start = joined.len();
            joined.push_str(&piece);
            let range = start..joined.len();
            match kind {
                SpanKind::Plain => {}
                SpanKind::Bold => list.add_span(
                    range,
                    base.clone().weight(Weight::BOLD).color(p.text_primary),
                ),
                SpanKind::Code => list.add_span(
                    range,
                    base.clone()
                        .family(&mono)
                        .font_size(size - 1.0)
                        .weight(Weight::NORMAL)
                        .color(p.syn_string),
                ),
            }
        }
        let mut layout = TextLayout::new();
        layout.set_text(&joined, list, None);
        layout
    })
    .style(|s| s.width_full().min_width(0.0).flex_shrink(1.0))
}

fn reply_view(text: &str, theme: RwSignal<PhazeTheme>) -> impl IntoView {
    use super::chat_markdown::{blocks, Block};
    floem::views::v_stack_from_iter(blocks(text).into_iter().map(move |block| {
        match block {
            Block::Code { text, .. } => container(label(move || text.clone()).style(move |s| {
                let p = theme.get().palette;
                s.font_family("monospace".to_string())
                    .font_size(12.0)
                    .color(p.text_primary)
                    .line_height(1.4)
                    .min_width(0.0)
            }))
            .style(move |s| {
                let p = theme.get().palette;
                s.width_full()
                    .min_width(0.0)
                    .padding_horiz(10.0)
                    .padding_vert(8.0)
                    .border_radius(crate::tokens::radius::MD)
                    .background(p.bg_deep)
            })
            .into_any(),
            Block::Heading(text) => inline_text(text, 14.0, true, theme).into_any(),
            Block::Text(text) => inline_text(text, 13.0, false, theme).into_any(),
        }
    }))
    .style(|s| {
        s.flex_col()
            .gap(8.0)
            .width_full()
            .min_width(0.0)
            .flex_shrink(1.0)
    })
}

/// The message list's key for a row. A row is built from a copy of its
/// message, so the key must change whenever what the row shows changes
/// (the text streaming in, the end of loading, an error, which row is last);
/// with the index alone, Floem keeps the old row and the reply never shows.
/// One line of the History list: a conversation and what is shown under
/// its title.
#[derive(Clone)]
struct HistoryRow {
    meta: ConversationMetadata,
    subtitle: String,
}

/// The History list: the recent conversations, or, while a search has
/// answered, the conversations it found with a snippet of each.
fn history_rows(
    recent: Vec<ConversationMetadata>,
    hits: Option<Vec<phazeai_core::ContentHit>>,
) -> Vec<HistoryRow> {
    match hits {
        None => recent
            .into_iter()
            .map(|meta| HistoryRow {
                subtitle: format!("{} msgs · {}", meta.message_count, meta.updated_at),
                meta,
            })
            .collect(),
        Some(hits) => hits
            .into_iter()
            .map(|h| HistoryRow {
                subtitle: match h.matches {
                    0 => format!("title · {}", h.snippet),
                    1 => format!("1 message · {}", h.snippet),
                    n => format!("{n} messages · {}", h.snippet),
                },
                meta: h.meta,
            })
            .collect(),
    }
}

fn row_key(index: usize, msg: &ChatMessage, is_last: bool) -> (usize, u64, bool, bool, bool) {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    msg.content.hash(&mut h);
    (index, h.finish(), msg.loading, msg.is_error, is_last)
}

/// Compaction carried from one send to the next.
///
/// The agent folds the oldest messages into a model-written summary when the
/// conversation nears the context budget. Because the panel rebuilds the
/// agent's history from the UI message list on every send, that summary would
/// otherwise be lost and the same messages re-summarised each turn. The panel
/// keeps the summary and the prefix of the UI list it stands for, so the next
/// send starts from the summary and only the messages after that prefix.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompactionState {
    /// The summary of `messages[..folded]`.
    pub summary: String,
    /// How many UI messages, from the start of the list, the summary covers.
    pub folded: usize,
}

/// Shared slot for diff approval: carries the oneshot sender for Approve/Reject.
type DiffApproveSlot = Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<bool>>>>;
/// Resolves a pending file-change review with what to write.
type DiffAnswerSlot = Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<DiffAnswer>>>>;

/// What the background AI thread sends to the Floem UI thread.
#[derive(Clone, Debug)]
enum ChatUpdate {
    /// Partial streamed text — contains the FULL accumulated text so far.
    Partial(String),
    /// Generation complete — final text.
    Done(String),
    /// Tool execution started.
    ToolStart { name: String },
    /// Tool execution finished.
    ToolResult { name: String, summary: String },
    /// An error occurred.
    Err(String),
    /// The user cancelled generation via the Stop button.
    Cancelled(String),
    /// MCP server process(es) were restarted (stdio recovery).
    McpStatus(String),
    /// Something the user should know about this run (shown as a toast).
    Notice(String),
    /// A file-write tool wants user approval. Contains before/after content
    /// and a slot to resolve the blocking diff hook in the agent thread.
    DiffApprovalNeeded {
        path: String,
        before: String,
        after: String,
        slot: DiffAnswerSlot,
    },
    /// A non-file tool wants user approval before running.
    ToolApprovalNeeded {
        name: String,
        params_display: String,
        slot: DiffApproveSlot,
    },
    /// Cumulative token counts for the completed run.
    /// One model call's usage, and what it is billed as (`None`: not known).
    CallUsage {
        usage: phazeai_core::llm::Usage,
        billed: Option<(phazeai_core::ProviderId, String)>,
    },
    /// The run folded earlier messages into a summary; the next send starts
    /// from this state instead of re-summarising them.
    Compacted(CompactionState),
}

fn format_chat_error(raw: &str) -> String {
    let lower = raw.to_lowercase();
    if lower.contains("ollama") && lower.contains("not found") && lower.contains("model") {
        return format!(
            "Error: {raw}\n\nHint: selected Ollama model is missing.\nTry:\n- ollama pull {} (8 GB graphics card), or qwen3.5:4b on a smaller one\n- open Settings and switch to an installed model",
            phazeai_core::constants::models::DEFAULT_OLLAMA_MODEL
        );
    }
    if lower.contains("connection refused") && lower.contains("11434") {
        return format!(
            "Error: {raw}\n\nHint: Ollama may not be running.\nStart it with `ollama serve`."
        );
    }
    format!("Error: {raw}")
}

// ── Helpers ───────────────────────────────────────────────────────────────────

fn now_str() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    // RFC3339-ish: YYYY-MM-DDTHH:MM:SSZ
    let secs = now;
    let days = secs / 86400;
    let rem = secs % 86400;
    let hours = rem / 3600;
    let mins = (rem % 3600) / 60;
    let s = rem % 60;
    // Convert Unix days-since-epoch to civil date using Howard Hinnant's algorithm.
    let z = days as i64 + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let day = doy - (153 * mp + 2) / 5 + 1; // [1, 31]
    let month = mp + if mp < 10 { 3 } else { -9 }; // [1, 12]
    let year = y + if month <= 2 { 1 } else { 0 };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        year, month, day, hours, mins, s
    )
}

fn save_conversation(
    messages: &[ChatMessage],
    conversation_id: &str,
    model_name: &str,
    workspace_root: &std::path::Path,
) {
    let store = ConversationStore::new().unwrap_or_else(|_| ConversationStore::default());

    let saved_messages: Vec<SavedMessage> = messages
        .iter()
        .map(|m| SavedMessage {
            role: match m.role {
                ChatRole::User => "user".into(),
                ChatRole::Assistant => "assistant".into(),
                ChatRole::Tool => "tool".into(),
            },
            content: m.content.clone(),
            timestamp: now_str(),
            tool_name: None,
        })
        .collect();

    let title = messages
        .iter()
        .find_map(|m| {
            if m.role == ChatRole::User {
                let t = m.content.chars().take(80).collect::<String>();
                Some(if m.content.len() > 80 {
                    format!("{}...", t)
                } else {
                    t
                })
            } else {
                None
            }
        })
        .unwrap_or_else(|| "Untitled".into());

    let cwd = Some(workspace_root.display().to_string());

    let metadata = ConversationMetadata {
        id: conversation_id.to_string(),
        title,
        created_at: now_str(),
        updated_at: now_str(),
        message_count: saved_messages.len(),
        model: model_name.to_string(),
        project_dir: cwd,
    };

    let conversation = SavedConversation {
        metadata,
        messages: saved_messages,
        system_prompt: None,
    };

    let _ = store.save(&conversation);
}

fn shape_retry_prior_messages(
    messages: &[ChatMessage],
    retry_user_message: &str,
) -> Vec<ChatMessage> {
    let mut prior_messages = messages.to_vec();
    while let Some(last) = prior_messages.last() {
        if last.role == ChatRole::User {
            break;
        }
        prior_messages.pop();
    }
    if prior_messages
        .last()
        .map(|m| m.role == ChatRole::User && m.content == retry_user_message)
        .unwrap_or(false)
    {
        prior_messages.pop();
    }
    prior_messages
}

/// The history a run starts from, rebuilt from the UI message list.
struct RebuiltHistory {
    history: ConversationHistory,
    /// The UI index each history message came from, in order.
    origins: Vec<usize>,
}

/// Rebuild the model-facing history from the UI list. An earlier compaction's
/// summary stands in for `prior[..folded]`; loading bubbles, error bubbles and
/// tool status cards are left out (tool cards are UI-level and not part of
/// the strict role schema providers expect); a trailing copy of
/// `user_message` (a retry) is skipped because the agent adds it itself.
fn rebuild_history(
    system_prompt: Option<&str>,
    prior: &[ChatMessage],
    user_message: &str,
    compaction: Option<&CompactionState>,
) -> RebuiltHistory {
    let mut history = ConversationHistory::new();
    if let Some(prompt) = system_prompt {
        history.set_system_prompt(prompt);
    }
    let folded = compaction.map_or(0, |c| {
        history.set_summary(c.summary.as_str());
        c.folded.min(prior.len())
    });
    let mut origins = Vec::new();
    for (idx, msg) in prior.iter().enumerate().skip(folded) {
        if msg.loading {
            continue;
        }
        let is_duplicated_retry_user =
            idx + 1 == prior.len() && msg.role == ChatRole::User && msg.content == user_message;
        if is_duplicated_retry_user {
            continue;
        }
        match msg.role {
            ChatRole::User => history.add_user_message(msg.content.clone()),
            ChatRole::Assistant if !msg.is_error => {
                history.add_assistant_message(msg.content.clone())
            }
            ChatRole::Assistant | ChatRole::Tool => continue,
        }
        origins.push(idx);
    }
    // The history caps its message count by dropping from the front; keep the
    // origins aligned with what is left.
    let dropped = origins.len().saturating_sub(history.len());
    origins.drain(..dropped);
    RebuiltHistory { history, origins }
}

/// The compaction state the next send should start from, after a run whose
/// history was rebuilt with `origins` and whose own user message sits at UI
/// index `user_index`. `folded` is how many history messages the run folded
/// (always from the front) and `summary` the summary it left. `None` means
/// nothing new was folded: keep the state already held.
fn compaction_after_run(
    origins: &[usize],
    user_index: usize,
    folded: usize,
    summary: Option<&str>,
) -> Option<CompactionState> {
    if folded == 0 {
        return None;
    }
    Some(CompactionState {
        summary: summary?.to_string(),
        // The UI message the first kept history message came from. When every
        // rebuilt message was folded, the run's own user message is the first
        // kept one, so the summary covers everything before it.
        folded: origins.get(folded).copied().unwrap_or(user_index),
    })
}

type SharedCheckpoints = Arc<std::sync::Mutex<Checkpoints>>;

struct SendToAiJob {
    user_message: String,
    prior_messages: Vec<ChatMessage>,
    /// Compaction carried from earlier sends (see [`CompactionState`]).
    compaction: Option<CompactionState>,
    settings: Settings,
    workspace_root: std::path::PathBuf,
    mode_hint: &'static str,
    /// Plan and Ask: the agent may only read (`Agent::with_read_only`).
    read_only: bool,
    /// An explicitly-activated skill, or None.
    active_skill: Option<Skill>,
    /// Brief skill menu for auto-select; injected when no skill is explicitly active.
    skills_menu: String,
    update_tx: std::sync::mpsc::SyncSender<ChatUpdate>,
    cancel_token: Arc<std::sync::atomic::AtomicBool>,
    /// The conversation's record of what each run wrote, for "Undo edits".
    checkpoints: SharedCheckpoints,
    /// Code search for the agent's `code_search` tools; `None` when it is turned off.
    code_search: Option<CodeSearch>,
    /// Files whose contents are in `user_message` (for the privacy audit log).
    attached_files: Vec<std::path::PathBuf>,
    /// Pictures sent with the message, for a vision model.
    images: Vec<phazeai_core::llm::ImageInput>,
}

/// What the chat's system prompt is built from, besides the model's budget.
struct ChatPromptParts<'a> {
    /// The open folder: the prompt names it and its kind of project.
    workspace_root: &'a Path,
    /// The project's rules (`project_instructions`).
    project_rules: &'a [Instructions],
    active_skill: Option<&'a Skill>,
    mode_hint: &'a str,
    /// The menu of skills, shown when no skill is active.
    skills_menu: &'a str,
    /// The branch and modified files (`collect_git_info`).
    git: (Option<String>, Vec<String>),
}

/// The chat's system prompt, built the way the CLI builds the agent's
/// (`SystemPromptBuilder`): the agent's core instructions (how to use its
/// tools, how to reply, what to ask before), the open folder and its kind of
/// project, then the project's rules (`project_instructions`: its rules
/// files, whichever tool they were written for, and the menu of those read
/// on demand) with the active skill (if any), the mode hint and, with no
/// skill active, the menu of skills, and the git state last. The rules and
/// skill together, and the skills menu, each take at most the instructions'
/// share of the model's context budget (`fit_instructions`), so a long rules
/// or skill file can't push a small local model's requests over budget,
/// where the trim would cut every tool result down to a bare marker. What
/// stays the same from request to request comes first and what changes
/// last, as a provider's prompt cache reuses the part of a prompt before its
/// first difference.
fn chat_system_prompt(parts: ChatPromptParts<'_>, context_budget: usize) -> String {
    let room = instructions_allowance(context_budget);
    let mut blocks = parts.project_rules.to_vec();
    if let Some(first) = blocks.first_mut() {
        first.heading = format!("{INSTRUCTIONS_TITLE}{}", first.heading);
    }
    blocks.extend(parts.active_skill.map(Skill::instructions));
    let instructions = if blocks.is_empty() {
        String::new()
    } else {
        fit_instructions(&blocks, room)
    };
    let menu = if parts.active_skill.is_none() && !parts.skills_menu.is_empty() {
        fit_instructions(&[Instructions::new(parts.skills_menu)], room)
    } else {
        String::new()
    };
    let (branch, dirty_files) = parts.git;
    SystemPromptBuilder::new()
        .with_context_budget(context_budget)
        .with_project_root(parts.workspace_root.to_path_buf())
        .with_section(instructions)
        .with_section(parts.mode_hint)
        .with_section(menu)
        .with_git_info(branch, dirty_files)
        .build()
}

fn send_to_ai(job: SendToAiJob) {
    let SendToAiJob {
        user_message,
        prior_messages,
        compaction,
        settings,
        workspace_root,
        mode_hint,
        read_only,
        active_skill,
        skills_menu,
        update_tx,
        cancel_token,
        checkpoints,
        code_search,
        attached_files,
        images,
    } = job;

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                let _ = update_tx.send(ChatUpdate::Err(format!("Runtime error: {e}")));
                return;
            }
        };

        rt.block_on(async move {
            // #region agent log
            phazeai_core::debug_ndjson::log(
                "0179af",
                "full-ide-sweep",
                "H13",
                "chat.rs:send_to_ai",
                "send_to_ai started",
                serde_json::json!({
                    "userMessageLen": user_message.len(),
                    "priorMessages": prior_messages.len(),
                    "modeHintEmpty": mode_hint.is_empty(),
                }),
            );
            // #endregion
            let billed_model = settings.billed_model();
            let client = match settings.build_llm_client() {
                Ok(c) => c,
                Err(e) => {
                    let _ = update_tx.send(ChatUpdate::Err(format!("LLM init error: {e}")));
                    return;
                }
            };
            let project_rules = project_instructions(&workspace_root);
            let system_prompt = chat_system_prompt(
                ChatPromptParts {
                    workspace_root: &workspace_root,
                    project_rules: &project_rules,
                    active_skill: active_skill.as_ref(),
                    mode_hint,
                    skills_menu: &skills_menu,
                    git: collect_git_info(&workspace_root),
                },
                settings.context_budget(),
            );
            // The UI index of this run's user message: the bubble pushed (or,
            // on a retry, kept) right after `prior_messages`.
            let user_index = prior_messages.len();
            let RebuiltHistory { history, origins } = rebuild_history(
                (!system_prompt.is_empty()).then_some(system_prompt.as_str()),
                &prior_messages,
                &user_message,
                compaction.as_ref(),
            );
            // #region agent log
            phazeai_core::debug_ndjson::log(
                "0179af",
                "full-ide-sweep",
                "H14",
                "chat.rs:send_to_ai",
                "conversation restored before run",
                serde_json::json!({
                    "restored": origins.len(),
                    "foldedUiMessages": compaction.as_ref().map_or(0, |c| c.folded),
                    "hasSummary": history.summary().is_some(),
                }),
            );
            // #endregion
            let shared_conversation = std::sync::Arc::new(tokio::sync::Mutex::new(history));
            let conversation_after_run = shared_conversation.clone();

            // Diff review hook — blocks the agent before any file write until
            // the user approves or rejects the change in the chat panel.
            let diff_update_tx = update_tx.clone();
            let diff_hook: DiffHookFn = Box::new(move |path, before, after| {
                let tx = diff_update_tx.clone();
                Box::pin(async move {
                    let (os_tx, os_rx) = tokio::sync::oneshot::channel::<DiffAnswer>();
                    let slot = Arc::new(std::sync::Mutex::new(Some(os_tx)));
                    let _ = tx.send(ChatUpdate::DiffApprovalNeeded {
                        path,
                        before,
                        after,
                        slot,
                    });
                    os_rx.await.unwrap_or(DiffAnswer::Reject)
                })
            });

            // Permission rules and hooks: the user's `[permissions]` and
            // `[hooks]`, plus the project's own deny and ask rules.
            let permissions = Arc::new(settings.permissions(Some(&workspace_root)));
            for warning in permissions.warnings() {
                tracing::warn!("permission rules: {warning}");
            }

            // Tool approval hook. Writes and edits go through the diff hook
            // above, which already gates the write; tools that only read
            // (files, search, `todo`, `subagent`) run unasked, as reading
            // is checked by the privacy policy. An `ask` rule asks anyway.
            let approval_update_tx = update_tx.clone();
            let approval_fn: ApprovalFn = Box::new(move |name, params| {
                let read_only = ToolApprovalManager::default().classify_tool(&name, &params)
                    == ToolPermission::ReadOnly;
                let reviewed = matches!(name.as_str(), "write_file" | "edit_file");
                if reviewed || (read_only && !rule_says_ask()) {
                    return Box::pin(async { true });
                }
                let tx = approval_update_tx.clone();
                let params_display =
                    serde_json::to_string_pretty(&params).unwrap_or_else(|_| params.to_string());
                Box::pin(async move {
                    let (os_tx, os_rx) = tokio::sync::oneshot::channel::<bool>();
                    let slot = Arc::new(std::sync::Mutex::new(Some(os_tx)));
                    let _ = tx.send(ChatUpdate::ToolApprovalNeeded {
                        name,
                        params_display,
                        slot,
                    });
                    os_rx.await.unwrap_or(false)
                })
            });

            let mut agent = Agent::new(client)
                .with_context_budget(settings.context_budget())
                .with_max_iterations(settings.agent.max_iterations())
                .with_cancel_token(cancel_token)
                .with_read_only(Arc::new(std::sync::atomic::AtomicBool::new(read_only)))
                .with_shared_conversation(shared_conversation)
                .with_diff_hook(diff_hook)
                .with_checkpoints(checkpoints)
                .with_approval(approval_fn)
                .with_permissions(permissions)
                .with_subagents(settings.subagent_config(Some(&workspace_root)));

            // Let the agent search the workspace's code.
            if let Some(search) = code_search {
                agent.register_tool(Box::new(CodeSearchTool::new(search.clone())));
                agent.register_deferred_tool(Box::new(BuildIndexTool::new(search)));
            }

            // Connect to MCP servers
            let mcp_configs = phazeai_core::mcp::McpManager::load_config(&workspace_root);
            if !mcp_configs.is_empty() {
                let mut mcp_manager = phazeai_core::mcp::McpManager::new();
                mcp_manager.connect_all(&mcp_configs);
                agent.register_mcp_tools(std::sync::Arc::new(std::sync::Mutex::new(mcp_manager)));
            }
            // #region agent log
            phazeai_core::debug_ndjson::log(
                "0179af",
                "full-ide-sweep",
                "H15",
                "chat.rs:send_to_ai",
                "mcp config load/connect stage complete",
                serde_json::json!({ "mcpConfigCount": mcp_configs.len() }),
            );
            // #endregion

            let (agent_tx, mut agent_rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();

            let run_fut = phazeai_core::privacy::audit::scope(
                attached_files,
                agent.run_with_images_and_events(&user_message, images, agent_tx),
            );
            // Forwards events to the panel and returns the update that ends
            // the run (sent last, after the compaction state below).
            let drain_fut = async {
                let mut accumulated = String::new();
                let mut final_update = None;
                while let Some(event) = agent_rx.recv().await {
                    match event {
                        AgentEvent::TextDelta(text) => {
                            accumulated.push_str(&text);
                            let _ = update_tx.send(ChatUpdate::Partial(accumulated.clone()));
                        }
                        AgentEvent::ToolStart { name } => {
                            let _ = update_tx.send(ChatUpdate::ToolStart { name });
                        }
                        AgentEvent::ToolResult { name, summary, .. } => {
                            let _ = update_tx.send(ChatUpdate::ToolResult { name, summary });
                        }
                        AgentEvent::McpReconnected { servers } => {
                            let msg = if servers.len() == 1 {
                                format!("MCP server '{}' reconnected", servers[0])
                            } else {
                                format!("MCP servers reconnected: {}", servers.join(", "))
                            };
                            let _ = update_tx.send(ChatUpdate::McpStatus(msg));
                        }
                        AgentEvent::ContextCompacted {
                            messages_folded,
                            tokens_before,
                            tokens_after,
                        } => {
                            let _ = update_tx.send(ChatUpdate::Notice(format!(
                                "Summarised {messages_folded} earlier messages to stay within \
                                 the context budget (~{tokens_before} → ~{tokens_after} tokens)"
                            )));
                        }
                        AgentEvent::ToolResultsCleared {
                            results,
                            inputs,
                            tokens_before,
                            tokens_after,
                        } => {
                            let _ = update_tx.send(ChatUpdate::Notice(format!(
                                "Cleared {} to stay within the context budget \
                                 (~{tokens_before} → ~{tokens_after} tokens)",
                                phazeai_core::cleared_summary(results, inputs)
                            )));
                        }
                        AgentEvent::CallUsage(usage) => {
                            let _ = update_tx.send(ChatUpdate::CallUsage {
                                usage,
                                billed: billed_model.clone(),
                            });
                        }
                        // A helper's call: same provider, its own model.
                        AgentEvent::SubagentUsage { model, usage } => {
                            let _ = update_tx.send(ChatUpdate::CallUsage {
                                usage,
                                billed: Some((settings.llm.provider.to_provider_id(), model)),
                            });
                        }
                        AgentEvent::Complete { .. } => {
                            final_update = Some(ChatUpdate::Done(accumulated.clone()));
                            // #region agent log
                            phazeai_core::debug_ndjson::log(
                                "0179af",
                                "full-ide-sweep",
                                "H16",
                                "chat.rs:send_to_ai",
                                "agent stream completed",
                                serde_json::json!({ "finalTextLen": accumulated.len() }),
                            );
                            // #endregion
                            break;
                        }
                        AgentEvent::Error(e) => {
                            // Cancellation is a normal user action — don't treat it as an error.
                            if e == "Cancelled" {
                                final_update = Some(ChatUpdate::Cancelled(accumulated.clone()));
                                // #region agent log
                                phazeai_core::debug_ndjson::log(
                                    "0179af",
                                    "full-ide-sweep",
                                    "H16",
                                    "chat.rs:send_to_ai",
                                    "agent stream cancelled",
                                    serde_json::json!({ "partialTextLen": accumulated.len() }),
                                );
                                // #endregion
                            } else {
                                final_update = Some(ChatUpdate::Err(e));
                                // #region agent log
                                phazeai_core::debug_ndjson::log(
                                    "0179af",
                                    "full-ide-sweep",
                                    "H16",
                                    "chat.rs:send_to_ai",
                                    "agent stream errored",
                                    serde_json::json!({ "partialTextLen": accumulated.len() }),
                                );
                                // #endregion
                            }
                            break;
                        }
                        _ => {}
                    }
                }
                final_update
            };

            let (_, final_update) = tokio::join!(run_fut, drain_fut);

            // Carry any compaction into the next send. It goes out before the
            // run's final update, so the panel holds the new state by the time
            // it lets the user send again.
            {
                let conv = conversation_after_run.lock().await;
                if let Some(state) =
                    compaction_after_run(&origins, user_index, conv.folded_count(), conv.summary())
                {
                    let _ = update_tx.send(ChatUpdate::Compacted(state));
                }
            }
            if let Some(update) = final_update {
                let _ = update_tx.send(update);
            }
        });
    });
}

// ── Chat Panel ────────────────────────────────────────────────────────────────

/// Full AI chat panel with real streaming responses and neon-glass aesthetics.
///
/// `ai_thinking` — shared signal from `IdeState`; set to `true` while the AI
/// is generating a response so the sentient gutter glows.
///
/// Settings are re-loaded from disk on each send so model/provider changes in
/// the settings panel take effect immediately without restarting.
/// A chat message with its `@file` mentions expanded.
#[derive(Debug, Default)]
struct ExpandedMentions {
    prompt: String,
    /// Files whose contents were attached (for the privacy audit log).
    attached: Vec<std::path::PathBuf>,
    /// Mentions left out by the privacy policy: (mention, reason).
    blocked: Vec<(String, String)>,
    /// Pictures mentioned (`@docs/shot.png`), sent to the model as images.
    images: Vec<phazeai_core::llm::ImageInput>,
    /// Pictures that couldn't be sent: (mention, reason).
    unreadable: Vec<(String, String)>,
}

/// Add newly picked pictures to those already waiting, leaving out repeats
/// and any past the per-message limit. Returns the list and how many were
/// left out for the limit.
fn merge_picked(
    waiting: &[std::path::PathBuf],
    picked: Vec<std::path::PathBuf>,
) -> (Vec<std::path::PathBuf>, usize) {
    let max = phazeai_core::llm::image::MAX_IMAGES_PER_MESSAGE;
    let mut kept = waiting.to_vec();
    let mut dropped = 0;
    for path in picked {
        if kept.contains(&path) {
            continue;
        }
        if kept.len() >= max {
            dropped += 1;
        } else {
            kept.push(path);
        }
    }
    (kept, dropped)
}

/// Starts the line under a chat message that names the pictures sent with it.
const PICTURES_NOTE: &str = "\n\n[Pictures: ";

/// The message as the chat shows it: the words, then the pictures sent.
fn with_pictures_note(text: &str, images: &[phazeai_core::llm::ImageInput]) -> String {
    if images.is_empty() {
        return text.to_string();
    }
    let labels: Vec<String> = images.iter().map(|i| i.label()).collect();
    format!("{text}{PICTURES_NOTE}{}]", labels.join(", "))
}

/// The words of a shown message, without the pictures line (Retry sends the
/// pictures themselves again, not their names).
fn strip_pictures_note(shown: &str) -> &str {
    match shown.rsplit_once(PICTURES_NOTE) {
        Some((text, labels)) if labels.ends_with(']') && !labels.contains('\n') => text,
        _ => shown,
    }
}

/// Pictures picked with the chat's attach button, read for sending.
#[derive(Debug, Default)]
struct PickedImages {
    images: Vec<phazeai_core::llm::ImageInput>,
    /// Files read (for the privacy audit log).
    attached: Vec<std::path::PathBuf>,
    /// Files left out: (file name, reason).
    refused: Vec<(String, String)>,
}

/// Read the pictures picked with the attach button. Unlike an `@mention`, a
/// picked file may be outside the workspace (a screenshot in the Pictures
/// folder): choosing it in the file dialog is the user's own say-so. Every
/// one still goes through the project's privacy policy, which also holds
/// the built-in secrets list.
fn load_picked_images(paths: &[std::path::PathBuf], root: &Path) -> PickedImages {
    let policy = phazeai_core::privacy::policy_for(root);
    let mut out = PickedImages::default();
    for path in paths {
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        if let Some(denial) = policy.check(path) {
            let reason = denial.reason();
            phazeai_core::privacy::audit::record_blocked_file(
                &policy.display_path(path),
                &reason,
                "attached picture",
            );
            out.refused.push((name, reason));
            continue;
        }
        if out.images.len() >= phazeai_core::llm::image::MAX_IMAGES_PER_MESSAGE {
            out.refused.push((
                name,
                format!(
                    "at most {} pictures go with one message",
                    phazeai_core::llm::image::MAX_IMAGES_PER_MESSAGE
                ),
            ));
            continue;
        }
        match phazeai_core::llm::ImageInput::from_path(path) {
            Ok(image) => {
                out.images.push(image);
                out.attached.push(path.clone());
            }
            Err(reason) => out.refused.push((name, reason)),
        }
    }
    out
}

/// Expand `@filename` mentions in a chat message into file context blocks.
///
/// Scans for `@path/to/file` tokens, resolves each relative to `root`,
/// reads file contents, and prepends them as context. Files denied by the
/// project's privacy policy are not read; the prompt says they were withheld
/// and each refusal is recorded in the privacy audit log.
fn expand_file_mentions(message: &str, root: &std::path::Path) -> ExpandedMentions {
    static RE: std::sync::LazyLock<Option<regex::Regex>> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"@([\w./\-]+\.\w+)").ok());
    let Some(re) = &*RE else {
        return ExpandedMentions {
            prompt: message.to_string(),
            ..Default::default()
        };
    };
    let mut context_blocks = Vec::new();
    let mut clean_msg = message.to_string();
    let mut out = ExpandedMentions::default();
    let policy = phazeai_core::privacy::policy_for(root);

    let canonical_root = root.canonicalize().ok();
    for cap in re.captures_iter(message) {
        let mention = &cap[1];
        let file_path = root.join(mention);
        let in_workspace = match (&canonical_root, file_path.canonicalize().ok()) {
            (Some(root), Some(path)) => path.starts_with(root),
            _ => false,
        };
        if file_path.is_file() && in_workspace {
            if let Some(denial) = policy.check(&file_path) {
                let reason = denial.reason();
                phazeai_core::privacy::audit::record_blocked_file(
                    &policy.display_path(&file_path),
                    &reason,
                    "@mention",
                );
                clean_msg = clean_msg.replace(
                    &format!("@{mention}"),
                    &format!("`{mention}` (not attached: {reason})"),
                );
                out.blocked.push((mention.to_string(), reason));
                continue;
            }
            if phazeai_core::llm::image::is_image_path(&file_path) {
                let loaded = if out.images.len() >= phazeai_core::llm::image::MAX_IMAGES_PER_MESSAGE
                {
                    Err(format!(
                        "at most {} pictures go with one message",
                        phazeai_core::llm::image::MAX_IMAGES_PER_MESSAGE
                    ))
                } else {
                    phazeai_core::llm::ImageInput::from_path(&file_path)
                };
                match loaded {
                    Ok(image) => {
                        out.attached.push(file_path.clone());
                        out.images.push(image);
                        clean_msg = clean_msg.replace(
                            &format!("@{mention}"),
                            &format!("`{mention}` (picture attached)"),
                        );
                    }
                    Err(reason) => {
                        clean_msg = clean_msg.replace(
                            &format!("@{mention}"),
                            &format!("`{mention}` (not attached: {reason})"),
                        );
                        out.unreadable.push((mention.to_string(), reason));
                    }
                }
                continue;
            }
            out.attached.push(file_path.clone());
            if let Ok(contents) = std::fs::read_to_string(&file_path) {
                // Truncate very large files
                let truncated = if contents.len() > 30_000 {
                    let end = contents.floor_char_boundary(30_000);
                    format!(
                        "{}...\n[truncated — {} bytes total]",
                        &contents[..end],
                        contents.len()
                    )
                } else {
                    contents
                };
                context_blocks.push(format!(
                    "<file path=\"{}\">\n{}\n</file>",
                    mention, truncated
                ));
            }
            // Remove the @mention from the visible message
            clean_msg = clean_msg.replace(&format!("@{mention}"), &format!("`{mention}`"));
        }
    }

    out.prompt = if context_blocks.is_empty() {
        if out.blocked.is_empty() && out.images.is_empty() && out.unreadable.is_empty() {
            message.to_string()
        } else {
            clean_msg
        }
    } else {
        format!(
            "I'm providing the following file(s) as context:\n\n{}\n\nUser request: {}",
            context_blocks.join("\n\n"),
            clean_msg
        )
    };
    out
}

#[allow(clippy::too_many_arguments)]
pub fn chat_panel(
    theme: RwSignal<PhazeTheme>,
    ai_thinking: RwSignal<bool>,
    chat_inject: RwSignal<Option<String>>,
    workspace_root: RwSignal<std::path::PathBuf>,
    code_search: Option<CodeSearch>,
    status_toast: RwSignal<Option<String>>,
    token_meter: RwSignal<phazeai_core::cost::Meter>,
    global_model_sig: RwSignal<String>,
) -> impl IntoView {
    let mut initial_messages = vec![ChatMessage {
        role: ChatRole::Assistant,
        content: "Welcome to PhazeAI. How can I help you?".to_string(),
        loading: false,
        is_error: false,
    }];
    let mut initial_id = ConversationStore::generate_id();

    if let Ok(store) = ConversationStore::new() {
        // Try multiple recent conversations so startup remains resilient if the
        // latest entry was quarantined/corrupt between index refreshes.
        if let Ok(recent) = store.list_recent(20) {
            for meta in recent {
                if let Ok(conv) = store.load(&meta.id) {
                    initial_id = meta.id.clone();
                    initial_messages.clear();
                    for m in conv.messages {
                        #[allow(clippy::wildcard_in_or_patterns)]
                        let role = match m.role.as_str() {
                            "user" => ChatRole::User,
                            "assistant" => ChatRole::Assistant,
                            "tool" | "system" | _ => ChatRole::Tool,
                        };
                        initial_messages.push(ChatMessage {
                            role,
                            content: m.content,
                            loading: false,
                            is_error: false,
                        });
                    }
                    break;
                }
            }
        }
    }

    // #region agent log
    phazeai_core::debug_ndjson::log(
        "0179af",
        "full-ide-sweep",
        "H25",
        "chat.rs:chat_panel",
        "chat panel initialized",
        serde_json::json!({
            "initialMessageCount": initial_messages.len(),
            "initialConversationId": initial_id,
        }),
    );
    // #endregion

    let conversation_id = create_rw_signal(initial_id);
    let messages: RwSignal<Vec<ChatMessage>> = create_rw_signal(initial_messages);
    // Search inside the chat (see `chat_find`).
    let find = super::chat_find::FindState::new();
    find.follow(messages);
    let input_text = create_rw_signal(String::new());
    // Pictures picked with the attach button, sent with the next message.
    let pending_images: RwSignal<Vec<std::path::PathBuf>> = create_rw_signal(Vec::new());
    // The pictures picked for the last message, sent again by Retry.
    let last_picked_images: RwSignal<Vec<std::path::PathBuf>> = create_rw_signal(Vec::new());
    let is_loading = create_rw_signal(false);
    let mode = create_rw_signal(AiMode::Chat);
    let current_cancel_token: RwSignal<Option<Arc<std::sync::atomic::AtomicBool>>> =
        create_rw_signal(None);
    // Summary of the oldest messages, carried across sends; reset whenever the
    // message list is replaced, since it refers to a prefix of that list.
    let compaction: RwSignal<Option<CompactionState>> = create_rw_signal(None);
    // What each run of this conversation wrote, so "Undo edits" can put it
    // back; `undoable` counts the runs that can be undone, for the button.
    let checkpoints: SharedCheckpoints = Arc::new(std::sync::Mutex::new(Checkpoints::new()));
    let undoable = create_rw_signal(0usize);
    {
        let checkpoints = checkpoints.clone();
        create_effect(move |_| {
            if !is_loading.get() {
                undoable.set(checkpoints.lock().map_or(0, |c| c.undoable()));
            }
        });
    }
    // A new or loaded conversation starts with nothing to undo.
    let forget_checkpoints: Rc<dyn Fn()> = {
        let checkpoints = checkpoints.clone();
        Rc::new(move || {
            if let Ok(mut c) = checkpoints.lock() {
                *c = Checkpoints::new();
            }
            undoable.set(0);
        })
    };

    // ── Diff review state ─────────────────────────────────────────────────────
    let diff_path: RwSignal<String> = create_rw_signal(String::new());
    let diff_before: RwSignal<String> = create_rw_signal(String::new());
    let diff_after: RwSignal<String> = create_rw_signal(String::new());
    let diff_slot: RwSignal<Option<DiffAnswerSlot>> = create_rw_signal(None);
    // One entry per hunk of the pending change: kept (true) or undone.
    let diff_keep: RwSignal<Vec<bool>> = create_rw_signal(Vec::new());

    // ── Tool approval state ───────────────────────────────────────────────────
    let approval_tool: RwSignal<String> = create_rw_signal(String::new());
    let approval_params: RwSignal<String> = create_rw_signal(String::new());
    let approval_slot: RwSignal<Option<DiffApproveSlot>> = create_rw_signal(None);

    // ── Skills state ──────────────────────────────────────────────────────────
    let available_skills: RwSignal<Vec<Skill>> = create_rw_signal({
        let root = workspace_root.get_untracked();
        discover_skills(Some(&root))
    });
    // Active skill name (shown in header badge); None = no explicit activation.
    let active_skill_name: RwSignal<Option<String>> = create_rw_signal(None);

    // Refresh skills when workspace changes.
    {
        let ws = workspace_root;
        create_effect(move |_| {
            let root = ws.get();
            available_skills.set(discover_skills(Some(&root)));
        });
    }

    // ── Active model display (click to edit, persists to settings) ───────────
    // Backed by global_model_sig so the status bar stays in sync.
    let active_model = global_model_sig;
    let model_editing: RwSignal<bool> = create_rw_signal(false);
    let model_edit_buf: RwSignal<String> = create_rw_signal(String::new());

    // ── Conversation history UI state (ROADMAP 2.2) ───────────────────────────
    let show_history: RwSignal<bool> = create_rw_signal(false);
    let history_items: RwSignal<Vec<ConversationMetadata>> = create_rw_signal(Vec::new());

    let refresh_history: Rc<dyn Fn()> = Rc::new(move || {
        if let Ok(store) = ConversationStore::new() {
            if let Ok(list) = store.list_recent(50) {
                history_items.set(list);
            }
        }
    });

    let welcome_msg = || ChatMessage {
        role: ChatRole::Assistant,
        content: "Welcome to PhazeAI. How can I help you?".to_string(),
        loading: false,
        is_error: false,
    };

    let new_conv: Rc<dyn Fn()> = {
        let forget_checkpoints = forget_checkpoints.clone();
        Rc::new(move || {
            if is_loading.get_untracked() {
                return;
            }
            (forget_checkpoints)();
            messages.set(vec![welcome_msg()]);
            compaction.set(None);
            conversation_id.set(ConversationStore::generate_id());
            show_history.set(false);
            active_skill_name.set(None);
        })
    };

    let load_conv: Rc<dyn Fn(String)> = {
        let forget_checkpoints = forget_checkpoints.clone();
        Rc::new(move |id: String| {
            if is_loading.get_untracked() {
                return;
            }
            if let Ok(store) = ConversationStore::new() {
                if let Ok(conv) = store.load(&id) {
                    (forget_checkpoints)();
                    let new_msgs: Vec<ChatMessage> = conv
                        .messages
                        .into_iter()
                        .map(|m| {
                            #[allow(clippy::wildcard_in_or_patterns)]
                            let role = match m.role.as_str() {
                                "user" => ChatRole::User,
                                "assistant" => ChatRole::Assistant,
                                "tool" | "system" | _ => ChatRole::Tool,
                            };
                            ChatMessage {
                                role,
                                content: m.content,
                                loading: false,
                                is_error: false,
                            }
                        })
                        .collect();
                    messages.set(new_msgs);
                    compaction.set(None);
                    conversation_id.set(id);
                    show_history.set(false);
                }
            }
        })
    };

    let delete_conv: Rc<dyn Fn(String)> = {
        let refresh = refresh_history.clone();
        let forget_checkpoints = forget_checkpoints.clone();
        Rc::new(move |id: String| {
            if let Ok(store) = ConversationStore::new() {
                let _ = store.delete(&id);
            }
            if conversation_id.get_untracked() == id {
                (forget_checkpoints)();
                messages.set(vec![welcome_msg()]);
                compaction.set(None);
                conversation_id.set(ConversationStore::generate_id());
            }
            (refresh)();
        })
    };

    let (update_tx, update_rx) = std::sync::mpsc::sync_channel::<ChatUpdate>(256);
    let update_signal = create_signal_from_channel(update_rx);

    create_effect(move |_| {
        if let Some(update) = update_signal.get() {
            match update {
                ChatUpdate::Partial(text) => {
                    messages.update(|list| {
                        if let Some(last) = list.last_mut() {
                            if last.role == ChatRole::Assistant && last.loading {
                                last.content = text;
                            }
                        }
                    });
                }
                ChatUpdate::ToolStart { name } => {
                    messages.update(|list| push_tool_start(list, &name));
                }
                ChatUpdate::ToolResult { name, summary } => {
                    messages.update(|list| apply_tool_result(list, &name, &summary));
                    let msgs = messages.get_untracked();
                    save_conversation(
                        &msgs,
                        &conversation_id.get_untracked(),
                        &Settings::load().llm.model,
                        &workspace_root.get_untracked(),
                    );
                }
                ChatUpdate::Done(text) => {
                    messages.update(|list| {
                        settle_tool_rows(list);
                        // Ensure we finalize any "hanging" assistant message
                        if let Some(last) = list.last_mut() {
                            if last.role == ChatRole::Assistant && last.loading {
                                last.content = if text.is_empty() {
                                    "(no response)".to_string()
                                } else {
                                    text
                                };
                                last.loading = false;
                            }
                        }
                    });
                    is_loading.set(false);
                    ai_thinking.set(false);
                    let msgs = messages.get_untracked();
                    save_conversation(
                        &msgs,
                        &conversation_id.get_untracked(),
                        &Settings::load().llm.model,
                        &workspace_root.get_untracked(),
                    );
                }
                ChatUpdate::Err(e) => {
                    messages.update(|list| {
                        settle_tool_rows(list);
                        // Remove any in-flight loading assistant message so the
                        // error bubble appears cleanly (no empty ghost bubble).
                        if let Some(last) = list.last() {
                            if last.loading && last.role == ChatRole::Assistant {
                                list.pop();
                            }
                        }
                        list.push(ChatMessage {
                            role: ChatRole::Assistant,
                            content: format_chat_error(&e),
                            loading: false,
                            is_error: true,
                        });
                    });
                    is_loading.set(false);
                    ai_thinking.set(false);
                    let msgs = messages.get_untracked();
                    save_conversation(
                        &msgs,
                        &conversation_id.get_untracked(),
                        &Settings::load().llm.model,
                        &workspace_root.get_untracked(),
                    );
                }
                ChatUpdate::McpStatus(msg) | ChatUpdate::Notice(msg) => {
                    crate::app::show_toast(status_toast, msg);
                }
                ChatUpdate::Compacted(state) => {
                    compaction.set(Some(state));
                }
                ChatUpdate::DiffApprovalNeeded {
                    path,
                    before,
                    after,
                    slot,
                } => {
                    let hunks = phazeai_core::review::hunks(&before, &after).len();
                    diff_keep.set(vec![true; hunks]);
                    diff_path.set(path);
                    diff_before.set(before);
                    diff_after.set(after);
                    diff_slot.set(Some(slot));
                }
                ChatUpdate::ToolApprovalNeeded {
                    name,
                    params_display,
                    slot,
                } => {
                    approval_tool.set(name);
                    approval_params.set(params_display);
                    approval_slot.set(Some(slot));
                }
                ChatUpdate::CallUsage { usage, billed } => {
                    let billed = billed.as_ref().map(|(p, m)| (p, m.as_str()));
                    token_meter.update(|m| m.add(billed, &usage));
                }
                ChatUpdate::Cancelled(partial) => {
                    // Stop also ends a wait for approval or diff review, so a
                    // prompt still on screen can no longer be answered.
                    approval_tool.set(String::new());
                    approval_params.set(String::new());
                    approval_slot.set(None);
                    diff_path.set(String::new());
                    diff_before.set(String::new());
                    diff_after.set(String::new());
                    diff_slot.set(None);
                    diff_keep.set(Vec::new());
                    messages.update(|list| {
                        settle_tool_rows(list);
                        // Finalise the loading assistant message (may be empty or partial).
                        if let Some(last) = list.last_mut() {
                            if last.role == ChatRole::Assistant && last.loading {
                                last.content = if partial.is_empty() {
                                    "(generation stopped)".to_string()
                                } else {
                                    partial
                                };
                                last.loading = false;
                                last.is_error = false;
                            }
                        }
                    });
                    is_loading.set(false);
                    ai_thinking.set(false);
                    current_cancel_token.set(None);
                    let msgs = messages.get_untracked();
                    save_conversation(
                        &msgs,
                        &conversation_id.get_untracked(),
                        &Settings::load().llm.model,
                        &workspace_root.get_untracked(),
                    );
                }
            }
        }
    });

    // ── Send closure ──────────────────────────────────────────────────────────

    let update_tx = Arc::new(update_tx);

    // `/btw` side questions: answered by PhazeAI Local beside the chat.
    let btw_state = super::btw::BtwState::new();

    let do_send: Rc<dyn Fn()> = Rc::new({
        let update_tx = update_tx.clone();
        let code_search = code_search.clone();
        let checkpoints = checkpoints.clone();
        let btw_state = btw_state.clone();
        move || {
            let text = input_text.get();
            // A side question runs even while a reply is, and never joins
            // the conversation.
            if let Some(question) = super::btw::btw_question(&text) {
                let question = question.to_string();
                input_text.set(String::new());
                btw_state.ask(
                    &question,
                    super::btw::session_lines(&messages.get_untracked()),
                );
                return;
            }
            let trimmed = text.trim().to_string();
            if trimmed.is_empty() || is_loading.get() {
                // #region agent log
                phazeai_core::debug_ndjson::log(
                    "0179af",
                    "full-ide-sweep",
                    "H20",
                    "chat.rs:do_send",
                    "send blocked before dispatch",
                    serde_json::json!({
                        "trimmedEmpty": trimmed.is_empty(),
                        "isLoading": is_loading.get(),
                    }),
                );
                // #endregion
                return;
            }
            let prior_messages = messages.get_untracked();

            // ── Slash skill detection ─────────────────────────────────────────
            // If the message starts with /skill-name, activate that skill.
            // The slash token is stripped from the visible message.
            let (resolved_prompt_raw, resolved_skill) = {
                let skills = available_skills.get_untracked();
                if trimmed.starts_with('/') {
                    let word_end = trimmed
                        .find(|c: char| c.is_whitespace())
                        .unwrap_or(trimmed.len());
                    let slash_word = &trimmed[1..word_end]; // strip leading /
                    if let Some(skill) = find_skill(&skills, slash_word) {
                        active_skill_name.set(Some(skill.name.clone()));
                        let rest = trimmed[word_end..].trim().to_string();
                        let msg = if rest.is_empty() {
                            format!("(Using skill: {})", skill.name)
                        } else {
                            rest
                        };
                        (msg, Some(skill.clone()))
                    } else {
                        // Unknown slash word — pass through as-is
                        (trimmed.clone(), None)
                    }
                } else {
                    (trimmed.clone(), None)
                }
            };
            let skills_menu_str = if resolved_skill.is_none() {
                skills_menu_block(&available_skills.get_untracked())
            } else {
                String::new()
            };

            // Expand @file mentions into context blocks before sending to AI
            let root = workspace_root.get_untracked();
            let expanded = expand_file_mentions(&resolved_prompt_raw, &root);
            let picked_paths = pending_images.get_untracked();
            let picked = load_picked_images(&picked_paths, &root);
            pending_images.set(Vec::new());
            last_picked_images.set(picked_paths);
            let prompt = expanded.prompt;
            let mut attached_files = expanded.attached;
            attached_files.extend(picked.attached);
            attached_files.extend(crate::panels::privacy::take_attachments());
            let mut images = expanded.images;
            images.extend(picked.images);
            if !expanded.blocked.is_empty() {
                let names: Vec<&str> = expanded.blocked.iter().map(|(m, _)| m.as_str()).collect();
                crate::app::show_toast(
                    status_toast,
                    format!("Not attached (privacy policy): {}", names.join(", ")),
                );
            }
            let unsent: Vec<String> = expanded
                .unreadable
                .iter()
                .chain(&picked.refused)
                .map(|(name, reason)| format!("{name} ({reason})"))
                .collect();
            if !unsent.is_empty() {
                crate::app::show_toast(
                    status_toast,
                    format!("Picture not sent: {}", unsent.join(", ")),
                );
            }
            let shown = with_pictures_note(&resolved_prompt_raw, &images);

            messages.update(|list| {
                list.push(ChatMessage {
                    role: ChatRole::User,
                    content: shown,
                    loading: false,
                    is_error: false,
                });
                list.push(ChatMessage {
                    role: ChatRole::Assistant,
                    content: String::new(),
                    loading: true,
                    is_error: false,
                });
            });
            input_text.set(String::new());
            is_loading.set(true);
            ai_thinking.set(true);

            let token = Arc::new(std::sync::atomic::AtomicBool::new(false));
            current_cancel_token.set(Some(token.clone()));

            // Re-read settings on every send so model/provider changes in the
            // settings panel take effect immediately (no restart needed).
            let live_settings = Settings::load();
            phazeai_core::tools::command_sandbox::configure(live_settings.sandbox.clone());
            let hint = mode.get_untracked().system_hint();
            // #region agent log
            phazeai_core::debug_ndjson::log(
                "0179af",
                "full-ide-sweep",
                "H21",
                "chat.rs:do_send",
                "dispatching send_to_ai from do_send",
                serde_json::json!({
                    "promptLen": prompt.len(),
                    "priorMessages": prior_messages.len(),
                    "modeHintEmpty": hint.is_empty(),
                    "hasCodeSearch": code_search.is_some(),
                }),
            );
            // #endregion
            send_to_ai(SendToAiJob {
                user_message: prompt,
                prior_messages,
                compaction: compaction.get_untracked(),
                settings: live_settings,
                workspace_root: root,
                mode_hint: hint,
                read_only: mode.get_untracked().is_read_only(),
                active_skill: resolved_skill,
                skills_menu: skills_menu_str,
                update_tx: (*update_tx).clone(),
                cancel_token: token,
                checkpoints: checkpoints.clone(),
                code_search: code_search.clone(),
                attached_files,
                images,
            });
        }
    });

    // ── Inject from context menu (Explain Selection / Generate Tests / Fix) ──
    {
        let do_send = do_send.clone();
        create_effect(move |_| {
            let Some(text) = chat_inject.get() else {
                return;
            };
            chat_inject.set(None);
            if text.trim().is_empty() || is_loading.get_untracked() {
                // Not dispatched. An editor action hands the file it quotes to
                // the privacy audit together with its prompt (see
                // `inject_editor_prompt` in app.rs); drop that hand-off with the
                // prompt so it is not attributed to an unrelated later send.
                let _ = crate::panels::privacy::take_attachments();
                if !text.trim().is_empty() {
                    crate::app::show_toast(
                        status_toast,
                        "AI chat is busy — try again when the current response finishes",
                    );
                }
                return;
            }
            input_text.set(text);
            do_send();
        });
    }

    // ── Header — neon strip + title ───────────────────────────────────────────

    // 2px accent-colored top strip (the "neon line" on top of the panel)
    // A thin accent line across the top of the chat that shows only while
    // the AI is working: a quiet "busy" signal visible from anywhere.
    let neon_strip = container(label(|| "")).style(move |s| {
        s.height(2.0).width_full().background(if is_loading.get() {
            theme.get().palette.accent
        } else {
            floem::peniko::Color::TRANSPARENT
        })
    });

    let new_btn = {
        let new_conv = new_conv.clone();
        let hov = create_rw_signal(false);
        container(
            label(|| "+ New")
                .style(move |s| s.font_size(11.0).color(theme.get().palette.text_muted)),
        )
        .style(move |s| {
            let p = &theme.get().palette;
            s.padding_horiz(8.0)
                .padding_vert(3.0)
                .border(1.0)
                .border_color(p.glass_border)
                .border_radius(4.0)
                .cursor(floem::style::CursorStyle::Pointer)
                .margin_right(6.0)
                .background(if hov.get() {
                    p.bg_elevated
                } else {
                    floem::peniko::Color::TRANSPARENT
                })
        })
        .on_event_stop(EventListener::PointerEnter, move |_| hov.set(true))
        .on_event_stop(EventListener::PointerLeave, move |_| hov.set(false))
        .on_click_stop(move |_| (new_conv)())
    };

    let history_btn = {
        let refresh = refresh_history.clone();
        let hov = create_rw_signal(false);
        container(
            label(move || {
                if show_history.get() {
                    "History ▴".to_string()
                } else {
                    "History ▾".to_string()
                }
            })
            .style(move |s| s.font_size(11.0).color(theme.get().palette.text_muted)),
        )
        .style(move |s| {
            let p = &theme.get().palette;
            let active = show_history.get();
            s.padding_horiz(8.0)
                .padding_vert(3.0)
                .border(1.0)
                .border_color(if active { p.accent } else { p.glass_border })
                .border_radius(4.0)
                .cursor(floem::style::CursorStyle::Pointer)
                .background(if active {
                    p.accent_dim
                } else if hov.get() {
                    p.bg_elevated
                } else {
                    floem::peniko::Color::TRANSPARENT
                })
        })
        .on_event_stop(EventListener::PointerEnter, move |_| hov.set(true))
        .on_event_stop(EventListener::PointerLeave, move |_| hov.set(false))
        .on_click_stop(move |_| {
            let open = !show_history.get_untracked();
            show_history.set(open);
            if open {
                (refresh)();
            }
        })
    };

    // Search inside this chat (also Ctrl+F while the chat has focus).
    let find_btn = {
        let hov = create_rw_signal(false);
        container(phaze_icon(
            icons::SEARCH,
            12.0,
            move |p| {
                if find.open.get() {
                    p.accent
                } else {
                    p.text_muted
                }
            },
            theme,
        ))
        .style(move |s| {
            let p = &theme.get().palette;
            s.padding_horiz(6.0)
                .padding_vert(4.0)
                .margin_right(6.0)
                .border_radius(4.0)
                .cursor(floem::style::CursorStyle::Pointer)
                .apply_if(hov.get() || find.open.get(), |s| {
                    s.background(p.bg_elevated)
                })
        })
        .on_event_stop(EventListener::PointerEnter, move |_| hov.set(true))
        .on_event_stop(EventListener::PointerLeave, move |_| hov.set(false))
        .on_click_stop(move |_| {
            if find.open.get_untracked() {
                find.close();
            } else {
                find.open.set(true);
            }
        })
    };

    // Skill badge — shows the active skill name and clears it on click.
    let skill_badge = dyn_container(
        move || active_skill_name.get(),
        move |name_opt| {
            if let Some(name) = name_opt {
                let hov = create_rw_signal(false);
                let badge_label = format!("⚡ {} ✕", name);
                container(
                    label(move || badge_label.clone())
                        .style(move |s| s.font_size(10.0).color(theme.get().palette.accent)),
                )
                .style(move |s| {
                    let p = &theme.get().palette;
                    s.padding_horiz(6.0)
                        .padding_vert(2.0)
                        .border(1.0)
                        .border_color(p.accent)
                        .border_radius(10.0)
                        .cursor(floem::style::CursorStyle::Pointer)
                        .margin_right(6.0)
                        .background(if hov.get() {
                            p.accent_dim
                        } else {
                            floem::peniko::Color::TRANSPARENT
                        })
                })
                .on_event_stop(EventListener::PointerEnter, move |_| hov.set(true))
                .on_event_stop(EventListener::PointerLeave, move |_| hov.set(false))
                .on_click_stop(move |_| active_skill_name.set(None))
                .into_any()
            } else {
                container(label(|| ""))
                    .style(|s| s.display(floem::style::Display::None))
                    .into_any()
            }
        },
    );

    // Model chip — shows active model; click to switch inline.
    let model_chip = dyn_container(
        move || model_editing.get(),
        move |editing| {
            if editing {
                // Edit mode: text input + confirm button
                let hov_ok = create_rw_signal(false);
                stack((
                    text_input(model_edit_buf)
                        .style(move |s| {
                            let p = theme.get().palette;
                            s.width(140.0)
                                .font_size(10.0)
                                .color(p.text_primary)
                                .background(p.bg_elevated)
                                .border(1.0)
                                .border_color(p.accent)
                                .border_radius(3.0)
                                .padding_horiz(4.0)
                                .padding_vert(2.0)
                        })
                        .on_event_stop(EventListener::KeyDown, move |e| {
                            if let floem::event::Event::KeyDown(ke) = e {
                                match ke.key.logical_key {
                                    floem::keyboard::Key::Named(
                                        floem::keyboard::NamedKey::Enter,
                                    ) => {
                                        let m = model_edit_buf.get_untracked();
                                        if !m.trim().is_empty() {
                                            let mut s = Settings::load();
                                            s.llm.model = m.trim().to_string();
                                            let _ = s.save();
                                            active_model.set(m.trim().to_string());
                                        }
                                        model_editing.set(false);
                                    }
                                    floem::keyboard::Key::Named(
                                        floem::keyboard::NamedKey::Escape,
                                    ) => {
                                        model_editing.set(false);
                                    }
                                    _ => {}
                                }
                            }
                        }),
                    container(
                        label(|| "✓")
                            .style(move |s| s.font_size(10.0).color(theme.get().palette.accent)),
                    )
                    .style(move |s| {
                        let p = theme.get().palette;
                        s.padding_horiz(5.0)
                            .padding_vert(2.0)
                            .margin_left(4.0)
                            .border(1.0)
                            .border_color(p.accent)
                            .border_radius(3.0)
                            .cursor(floem::style::CursorStyle::Pointer)
                            .background(if hov_ok.get() {
                                p.accent_dim
                            } else {
                                floem::peniko::Color::TRANSPARENT
                            })
                    })
                    .on_event_stop(EventListener::PointerEnter, move |_| hov_ok.set(true))
                    .on_event_stop(EventListener::PointerLeave, move |_| hov_ok.set(false))
                    .on_click_stop(move |_| {
                        let m = model_edit_buf.get_untracked();
                        if !m.trim().is_empty() {
                            let mut s = Settings::load();
                            s.llm.model = m.trim().to_string();
                            let _ = s.save();
                            active_model.set(m.trim().to_string());
                        }
                        model_editing.set(false);
                    }),
                ))
                .style(|s| s.items_center())
                .into_any()
            } else {
                // Display mode: clickable model name chip
                let hov = create_rw_signal(false);
                container(
                    label(move || active_model.get())
                        .style(move |s| s.font_size(10.0).color(theme.get().palette.text_muted)),
                )
                .style(move |s| {
                    let p = theme.get().palette;
                    s.padding_horiz(6.0)
                        .padding_vert(2.0)
                        .border(1.0)
                        .border_color(p.glass_border)
                        .border_radius(10.0)
                        .margin_right(6.0)
                        .cursor(floem::style::CursorStyle::Pointer)
                        .background(if hov.get() {
                            p.bg_elevated
                        } else {
                            floem::peniko::Color::TRANSPARENT
                        })
                })
                .on_event_stop(EventListener::PointerEnter, move |_| hov.set(true))
                .on_event_stop(EventListener::PointerLeave, move |_| hov.set(false))
                .on_click_stop(move |_| {
                    model_edit_buf.set(active_model.get_untracked());
                    model_editing.set(true);
                })
                .into_any()
            }
        },
    );

    let header_content = container(
        stack((
            container(
                stack((
                    phaze_icon(icons::AI, 14.0, move |p| p.accent, theme),
                    label(|| "  PHAZEAI").style(move |s| {
                        s.font_size(11.0)
                            .color(theme.get().palette.accent)
                            .font_weight(floem::text::Weight::BOLD)
                    }),
                ))
                .style(|s| s.items_center()),
            )
            .style(|s| s.flex_grow(1.0)),
            skill_badge,
            model_chip,
            new_btn,
            find_btn,
            history_btn,
        ))
        .style(|s| s.items_center().width_full()),
    )
    .style(move |s| {
        let t = theme.get();
        let p = &t.palette;
        s.padding_horiz(14.0)
            .padding_vert(10.0)
            .border_bottom(1.0)
            .border_color(p.glass_border)
            .width_full()
            .background(p.glass_bg)
    });

    let header = stack((neon_strip, header_content)).style(|s| s.flex_col().width_full());

    // ── Mode tabs (Chat / Ask / Debug / Plan / Edit) ──────────────────────────

    let all_modes = [
        AiMode::Chat,
        AiMode::Ask,
        AiMode::Debug,
        AiMode::Plan,
        AiMode::Edit,
    ];

    let mode_tab = |m: AiMode| {
        let is_hov = create_rw_signal(false);
        container(label(move || m.label()))
            .style(move |s| {
                let t = theme.get();
                let p = &t.palette;
                let active = mode.get() == m;
                s.padding_horiz(9.0)
                    .padding_vert(4.0)
                    .font_size(11.0)
                    .color(if active { p.accent } else { p.text_muted })
                    .background(if active {
                        p.accent_dim
                    } else if is_hov.get() {
                        p.bg_elevated
                    } else {
                        floem::peniko::Color::TRANSPARENT
                    })
                    .border_radius(4.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .apply_if(active, |s| s.border_bottom(2.0).border_color(p.accent))
            })
            .on_click_stop(move |_| {
                mode.set(m);
            })
            .on_event_stop(floem::event::EventListener::PointerEnter, move |_| {
                is_hov.set(true);
            })
            .on_event_stop(floem::event::EventListener::PointerLeave, move |_| {
                is_hov.set(false);
            })
    };

    // After a reply in Plan mode: carry the plan out (the agent may act again).
    let run_plan_btn = {
        let do_send = do_send.clone();
        let hov = create_rw_signal(false);
        let plan_ready = move || {
            mode.get() == AiMode::Plan
                && !is_loading.get()
                && floem::prelude::SignalWith::with(&messages, |list: &Vec<ChatMessage>| {
                    list.last().is_some_and(|m| {
                        m.role == ChatRole::Assistant
                            && !m.loading
                            && !m.is_error
                            && !m.content.trim().is_empty()
                    })
                })
        };
        container(label(|| "▶ Run plan"))
            .style(move |s| {
                let p = &theme.get().palette;
                s.margin_left(floem::unit::PxPctAuto::Auto)
                    .padding_horiz(9.0)
                    .padding_vert(3.0)
                    .font_size(11.0)
                    .color(p.accent)
                    .border(1.0)
                    .border_color(p.accent)
                    .border_radius(4.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .background(if hov.get() {
                        p.accent_dim
                    } else {
                        floem::peniko::Color::TRANSPARENT
                    })
                    .apply_if(!plan_ready(), |s| s.hide())
            })
            .on_event_stop(EventListener::PointerEnter, move |_| hov.set(true))
            .on_event_stop(EventListener::PointerLeave, move |_| hov.set(false))
            .on_click_stop(move |_| {
                if !plan_ready() {
                    return;
                }
                mode.set(AiMode::Chat);
                input_text.set(phazeai_core::RUN_PLAN_PROMPT.to_string());
                (do_send)();
            })
    };

    let mode_tabs = stack((
        mode_tab(all_modes[0]),
        mode_tab(all_modes[1]),
        mode_tab(all_modes[2]),
        mode_tab(all_modes[3]),
        mode_tab(all_modes[4]),
        run_plan_btn,
    ))
    .style(move |s| {
        let t = theme.get();
        let p = &t.palette;
        s.width_full()
            .background(p.glass_bg)
            .border_bottom(1.0)
            .border_color(p.glass_border)
            .items_center()
            .padding_horiz(4.0)
            .padding_vert(4.0)
    });

    let do_retry: Rc<dyn Fn()> = Rc::new({
        let update_tx = update_tx.clone();
        let code_search = code_search.clone();
        let checkpoints = checkpoints.clone();
        move || {
            if is_loading.get() {
                // #region agent log
                phazeai_core::debug_ndjson::log(
                    "0179af",
                    "full-ide-sweep",
                    "H22",
                    "chat.rs:do_retry",
                    "retry blocked due to loading state",
                    serde_json::json!({ "isLoading": true }),
                );
                // #endregion
                return;
            }

            let msgs = messages.get_untracked();
            let mut last_user_msg = None;
            for msg in msgs.iter().rev() {
                if msg.role == ChatRole::User {
                    last_user_msg = Some(msg.content.clone());
                    break;
                }
            }

            if let Some(user_msg) = last_user_msg {
                let prior_messages = shape_retry_prior_messages(&msgs, &user_msg);
                messages.update(|list| {
                    while let Some(last) = list.last() {
                        if last.role != ChatRole::User {
                            list.pop();
                        } else {
                            break;
                        }
                    }
                    list.push(ChatMessage {
                        role: ChatRole::Assistant,
                        content: String::new(),
                        loading: true,
                        is_error: false,
                    });
                });

                is_loading.set(true);
                ai_thinking.set(true);

                let token = Arc::new(std::sync::atomic::AtomicBool::new(false));
                current_cancel_token.set(Some(token.clone()));

                let root = workspace_root.get_untracked();
                let expanded = expand_file_mentions(strip_pictures_note(&user_msg), &root);
                let picked = load_picked_images(&last_picked_images.get_untracked(), &root);
                let prompt = expanded.prompt;
                let mut attached_files = expanded.attached;
                attached_files.extend(picked.attached);
                let mut images = expanded.images;
                images.extend(picked.images);
                let live_settings = Settings::load();
                phazeai_core::tools::command_sandbox::configure(live_settings.sandbox.clone());
                let hint = mode.get_untracked().system_hint();
                // #region agent log
                phazeai_core::debug_ndjson::log(
                    "0179af",
                    "full-ide-sweep",
                    "H23",
                    "chat.rs:do_retry",
                    "dispatching send_to_ai from retry",
                    serde_json::json!({
                        "promptLen": prompt.len(),
                        "sourceMessages": msgs.len(),
                        "priorMessages": prior_messages.len(),
                        "modeHintEmpty": hint.is_empty(),
                        "hasCodeSearch": code_search.is_some(),
                    }),
                );
                // #endregion
                let retry_skills_menu = skills_menu_block(&available_skills.get_untracked());
                send_to_ai(SendToAiJob {
                    user_message: prompt,
                    prior_messages,
                    compaction: compaction.get_untracked(),
                    settings: live_settings,
                    workspace_root: root,
                    mode_hint: hint,
                    read_only: mode.get_untracked().is_read_only(),
                    active_skill: None,
                    skills_menu: retry_skills_menu,
                    update_tx: (*update_tx).clone(),
                    cancel_token: token,
                    checkpoints: checkpoints.clone(),
                    code_search: code_search.clone(),
                    attached_files,
                    images,
                });
            } else {
                // #region agent log
                phazeai_core::debug_ndjson::log(
                    "0179af",
                    "full-ide-sweep",
                    "H24",
                    "chat.rs:do_retry",
                    "retry requested but no user message found",
                    serde_json::json!({ "messageCount": msgs.len() }),
                );
                // #endregion
            }
        }
    });

    // ── Message bubbles ───────────────────────────────────────────────────────

    let msg_list = dyn_stack(
        move || {
            let list = safe_get(messages, Vec::new());
            let len = list.len();
            list.into_iter()
                .enumerate()
                .map(|(i, msg)| (i, msg, i == len - 1))
                .collect::<Vec<_>>()
        },
        |(i, msg, is_last)| row_key(*i, msg, *is_last),
        move |(i, msg, is_last)| {
            let is_user = msg.role == ChatRole::User;
            let content = msg.content.clone();
            let loading = msg.loading;
            let is_error = msg.is_error;

            let text_content = if loading && content.is_empty() {
                "●●●".to_string()
            } else {
                content
            };
            let is_typing = loading && text_content.starts_with('●');
            let is_tool = msg.role == ChatRole::Tool;
            // Error messages always show retry; other AI messages only on the last one.
            // Use a signal read inside the style closure so it stays reactive.
            let show_retry_for_error = is_error && !is_user;
            let show_retry_for_last = !is_user && is_last && !is_tool;
            let do_retry_btn = do_retry.clone();
            let do_retry_btn2 = do_retry.clone();

            // Icon-only retry button shown at the trailing edge of normal AI messages.
            let icon_retry_btn = container(phaze_icon(
                icons::REFRESH,
                12.0,
                move |p| p.text_secondary,
                theme,
            ))
            .style(move |s| {
                let t = theme.get();
                let p = &t.palette;
                // Reactive: re-evaluate is_loading every render pass.
                let should_show = show_retry_for_last && !is_loading.get() && !is_error;
                s.padding(4.0)
                    .border_radius(4.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .hover(|s| s.background(p.bg_elevated))
                    .apply_if(!should_show, |s| s.display(floem::style::Display::None))
            })
            .on_click_stop(move |_| {
                (do_retry_btn)();
            });

            // "Undo edits" on the last AI message: puts back the files the
            // latest run with edits wrote, except any changed since.
            let undo_checkpoints = checkpoints.clone();
            let undo_btn = container(
                stack((
                    phaze_icon(icons::UNDO, 11.0, move |p| p.text_secondary, theme),
                    label(|| " Undo edits").style(move |s| {
                        s.font_size(11.0).color(theme.get().palette.text_secondary)
                    }),
                ))
                .style(|s| s.items_center()),
            )
            .style(move |s| {
                let t = theme.get();
                let p = &t.palette;
                let should_show = is_last && !is_user && !is_loading.get() && undoable.get() > 0;
                s.padding_horiz(6.0)
                    .padding_vert(3.0)
                    .border_radius(4.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .hover(|s| s.background(p.bg_elevated))
                    .apply_if(!should_show, |s| s.display(floem::style::Display::None))
            })
            .on_click_stop(move |_| {
                if is_loading.get_untracked() {
                    return;
                }
                let Ok(mut cp) = undo_checkpoints.lock() else {
                    return;
                };
                if let Some(report) = cp.undo_last() {
                    crate::app::show_toast(status_toast, report.summary());
                }
                undoable.set(cp.undoable());
            });

            // ✕ dismiss button — removes this error bubble from the message list.
            let dismiss_btn = container(
                label(|| "✕")
                    .style(move |s| s.font_size(10.0).color(theme.get().palette.text_muted)),
            )
            .style(move |s| {
                let t = theme.get();
                let p = &t.palette;
                s.padding(4.0)
                    .border_radius(4.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .hover(|s| s.background(p.error.with_alpha(0.15)))
                    .apply_if(!is_error, |s| s.display(floem::style::Display::None))
            })
            .on_click_stop(move |_| {
                messages.update(|list| {
                    if i < list.len() {
                        list.remove(i);
                        // The summary covers a prefix of the list; removing a
                        // bubble inside that prefix shortens it by one.
                        compaction.update(|c| {
                            if let Some(c) = c.as_mut() {
                                if i < c.folded {
                                    c.folded -= 1;
                                }
                            }
                        });
                    }
                });
            });

            // "Retry" text button shown inside error bubbles.
            let error_retry_btn = container(
                stack((
                    phaze_icon(icons::REFRESH, 11.0, move |p| p.error, theme),
                    label(|| " Retry")
                        .style(move |s| s.font_size(11.0).color(theme.get().palette.error)),
                ))
                .style(|s| s.items_center()),
            )
            .style(move |s| {
                let t = theme.get();
                let p = &t.palette;
                s.padding_horiz(8.0)
                    .padding_vert(4.0)
                    .border_radius(6.0)
                    .border(1.0)
                    .border_color(p.error.with_alpha(0.4))
                    .cursor(floem::style::CursorStyle::Pointer)
                    .margin_top(8.0)
                    .hover(|s| s.background(p.error.with_alpha(0.15)))
                    .apply_if(!show_retry_for_error, |s| {
                        s.display(floem::style::Display::None)
                    })
            })
            .on_click_stop(move |_| {
                (do_retry_btn2)();
            });

            container(
                stack((
                    // Row: tool-chip + message text + action buttons
                    stack((
                        stack((
                            phaze_icon(
                                icons::CHIP,
                                11.0,
                                move |p| if loading { p.accent } else { p.text_muted },
                                theme,
                            )
                            .style(move |s: floem::style::Style| {
                                s.margin_right(6.0)
                                    .apply_if(!is_tool, |s| s.display(floem::style::Display::None))
                            }),
                            {
                                // A finished or streaming reply is drawn as
                                // Markdown blocks; questions, tool rows,
                                // errors and the typing dots stay plain.
                                let as_markdown = !is_user && !is_tool && !is_error && !is_typing;
                                let plain_text = text_content.clone();
                                if as_markdown {
                                    reply_view(&text_content, theme).into_any()
                                } else {
                                    label(move || plain_text.clone())
                                        .style(move |s| {
                                            let t = theme.get();
                                            let p = &t.palette;
                                            s.font_size(if is_tool { 11.5 } else { 13.0 })
                                                .color(if is_user {
                                                    p.text_primary
                                                } else if is_error {
                                                    p.error
                                                } else if is_typing || (is_tool && loading) {
                                                    p.accent
                                                } else if is_tool {
                                                    p.text_muted
                                                } else {
                                                    p.text_secondary
                                                })
                                                .max_width_pct(100.0)
                                                // Flex items default to their content's
                                                // width; without this a long line pushes
                                                // the bubble past the panel instead of
                                                // wrapping.
                                                .min_width(0.0)
                                                .flex_shrink(1.0)
                                                .line_height(1.5)
                                                // A tool row is one quiet line.
                                                .apply_if(is_tool, |s| {
                                                    s.text_ellipsis().line_height(1.3)
                                                })
                                        })
                                        .into_any()
                                }
                            },
                        ))
                        .style(|s| s.items_center().flex_grow(1.0).min_width(0.0)),
                        // Retry icon (non-error AI messages) + dismiss ✕ (error messages)
                        stack((undo_btn, icon_retry_btn, dismiss_btn))
                            .style(|s| s.items_center().gap(2.0)),
                    ))
                    .style(|s| {
                        s.items_center()
                            .justify_between()
                            .width_full()
                            .min_width(0.0)
                    }),
                    // Error retry button below the error text (only for error bubbles)
                    error_retry_btn,
                ))
                .style(|s| s.flex_col().width_full().min_width(0.0)),
            )
            .style(move |s| {
                let t = theme.get();
                let p = &t.palette;
                let s = if is_user {
                    // Your turn: a soft filled block, no border or glow.
                    s.width_full()
                        .padding_horiz(12.0)
                        .padding_vert(9.0)
                        .background(p.bg_elevated)
                        .border_radius(crate::tokens::radius::LG)
                        .margin_top(6.0)
                        .margin_bottom(12.0)
                } else if is_tool {
                    // A tool call: one muted line under the turn it belongs to.
                    s.width_full()
                        .min_width(0.0)
                        .padding_horiz(4.0)
                        .padding_vert(2.0)
                        .margin_bottom(2.0)
                } else if is_error {
                    s.width_full()
                        .padding_horiz(12.0)
                        .padding_vert(9.0)
                        .background(p.error.with_alpha(0.08))
                        .border_radius(crate::tokens::radius::LG)
                        .margin_bottom(12.0)
                } else {
                    // A reply reads like a document: no box around it.
                    s.width_full()
                        .padding_horiz(4.0)
                        .padding_vert(4.0)
                        .margin_bottom(14.0)
                };
                // Search inside the chat: an outline on each match, a
                // stronger one with a tint on the current match.
                let (is_match, is_current) = find.mark(i);
                let accent = p.accent;
                let tint = p.accent_dim;
                s.apply_if(is_match, |s| {
                    s.border(1.0)
                        .border_color(accent.with_alpha(0.45))
                        .border_radius(crate::tokens::radius::LG)
                })
                .apply_if(is_current, |s| {
                    s.border(2.0).border_color(accent).background(tint)
                })
            })
            .scroll_when_current(find, i)
        },
    )
    .style(|s| s.flex_col().padding(10.0).gap(0.0).width_full());

    let messages_scroll = scroll(msg_list).style(|s| s.flex_grow(1.0).min_height(0.0).width_full());

    // ── Input bar ─────────────────────────────────────────────────────────────

    let do_send_btn = do_send.clone();
    let do_send_key = do_send.clone();
    let _ = do_send;

    let send_btn = container(
        stack((
            // Send state: enter arrow
            label(|| "↵").style(move |s| {
                s.font_size(14.0)
                    .color(theme.get().palette.bg_base)
                    .apply_if(is_loading.get(), |s| s.display(floem::style::Display::None))
            }),
            // Stop state: stop icon + "Stop" text
            stack((
                phaze_icon(icons::STOP, 12.0, move |p| p.text_primary, theme),
                label(|| " Stop").style(move |s| {
                    s.font_size(11.0)
                        .color(theme.get().palette.text_primary)
                        .font_weight(floem::text::Weight::MEDIUM)
                }),
            ))
            .style(move |s| {
                s.items_center().apply_if(!is_loading.get(), |s| {
                    s.display(floem::style::Display::None)
                })
            }),
        ))
        .style(|s| s.items_center().justify_center()),
    )
    .style(move |s| {
        let t = theme.get();
        let p = &t.palette;
        let loading = is_loading.get();
        s.height(32.0)
            .padding_horiz(if loading { 10.0 } else { 0.0 })
            .min_width(32.0)
            .background(if loading { p.bg_elevated } else { p.accent })
            .border_radius(8.0)
            .apply_if(loading, |s| s.border(1.0).border_color(p.glass_border))
            .items_center()
            .justify_center()
            .cursor(floem::style::CursorStyle::Pointer)
            .margin_left(8.0)
            // Glow on the send button when not loading
            .apply_if(!loading, |s| {
                s.width(32.0)
                    .box_shadow_blur(10.0)
                    .box_shadow_color(p.glow)
                    .box_shadow_spread(0.0)
                    .box_shadow_h_offset(0.0)
                    .box_shadow_v_offset(0.0)
            })
    })
    .on_click_stop(move |_| {
        // While a reply runs the button stops it, unless a `/btw` side
        // question is typed: that is sent beside the reply.
        let btw = super::btw::btw_question(&input_text.get_untracked()).is_some();
        if is_loading.get() && !btw {
            if let Some(token) = current_cancel_token.get() {
                token.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        } else {
            (do_send_btn)();
        }
    });

    // Floem's text_input handles Enter and Escape itself on KeyDown and
    // stops the event there, so a KeyDown listener never sees them: Enter
    // goes through `on_enter`, and Escape (Stop) is read on KeyUp, which the
    // input passes on.
    let input_widget = text_input(input_text)
        .on_enter(move || (do_send_key)())
        .style(move |s| {
            let t = theme.get();
            let p = &t.palette;
            s.flex_grow(1.0)
                .background(p.glass_bg)
                .border(1.0)
                .border_color(p.border_focus)
                .border_radius(8.0)
                .color(p.text_primary)
                .padding_horiz(12.0)
                .padding_vert(8.0)
                .font_size(13.0)
                .min_width(0.0)
        })
        .on_event_stop(EventListener::KeyUp, move |event| {
            if let Event::KeyUp(e) = event {
                if e.key.logical_key == Key::Named(floem::keyboard::NamedKey::Escape)
                    && is_loading.get_untracked()
                {
                    if let Some(token) = current_cancel_token.get_untracked() {
                        token.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                }
            }
        });

    // Attach pictures (a screenshot of a bug, a design to match) for a
    // vision model; they go with the next message.
    let attach_btn = container(phaze_icon(
        icons::IMAGE,
        15.0,
        move |p| p.text_secondary,
        theme,
    ))
    .style(move |s| {
        let p = &theme.get().palette;
        s.width(32.0)
            .height(32.0)
            .items_center()
            .justify_center()
            .border_radius(8.0)
            .margin_right(8.0)
            .border(1.0)
            .border_color(p.glass_border)
            .cursor(floem::style::CursorStyle::Pointer)
            .hover(|s| s.background(p.bg_elevated))
    })
    .on_click_stop(move |_| {
        let picked = rfd::FileDialog::new()
            .set_title("Attach pictures")
            .add_filter("Pictures", &["png", "jpg", "jpeg", "gif", "webp"])
            .pick_files();
        if let Some(paths) = picked {
            let (kept, dropped) = merge_picked(&pending_images.get_untracked(), paths);
            pending_images.set(kept);
            if dropped > 0 {
                crate::app::show_toast(
                    status_toast,
                    format!(
                        "At most {} pictures go with one message; {dropped} left out",
                        phazeai_core::llm::image::MAX_IMAGES_PER_MESSAGE
                    ),
                );
            }
        }
    });

    // The pictures waiting to go, each with a button that takes it off.
    let pending_row = dyn_stack(
        move || pending_images.get(),
        |path: &std::path::PathBuf| path.clone(),
        move |path: std::path::PathBuf| {
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let remove = path.clone();
            stack((
                label(move || name.clone())
                    .style(move |s| s.font_size(11.0).color(theme.get().palette.text_primary)),
                container(phaze_icon(
                    icons::CLOSE,
                    9.0,
                    move |p| p.text_secondary,
                    theme,
                ))
                .style(|s| {
                    s.margin_left(6.0)
                        .padding(2.0)
                        .cursor(floem::style::CursorStyle::Pointer)
                })
                .on_click_stop(move |_| {
                    pending_images.update(|list| list.retain(|p| *p != remove));
                }),
            ))
            .style(move |s| {
                let p = &theme.get().palette;
                s.items_center()
                    .padding_horiz(8.0)
                    .padding_vert(3.0)
                    .margin_right(6.0)
                    .border_radius(6.0)
                    .background(p.bg_elevated)
                    .border(1.0)
                    .border_color(p.glass_border)
            })
        },
    )
    .style(move |s| {
        s.flex_row()
            .flex_wrap(floem::style::FlexWrap::Wrap)
            .width_full()
            .margin_bottom(6.0)
            .apply_if(pending_images.get().is_empty(), |s| {
                s.display(floem::style::Display::None)
            })
    });

    let input_bar = container(
        stack((
            super::btw::btw_panel(btw_state, theme),
            pending_row,
            stack((attach_btn, input_widget, send_btn)).style(|s| s.items_center().width_full()),
        ))
        .style(|s| s.flex_col().width_full()),
    )
    .style(move |s| {
        let t = theme.get();
        let p = &t.palette;
        s.padding(10.0)
            .border_top(1.0)
            .border_color(p.glass_border)
            .width_full()
            .background(p.glass_bg)
    });

    // ── Conversation history panel (collapsible) ─────────────────────────────

    let history_panel = {
        let load_conv = load_conv.clone();
        let delete_conv = delete_conv.clone();
        // Search past chats by what was said in them: off the UI thread (it
        // reads every saved conversation), a moment after typing stops, and
        // only the newest search's answer is shown.
        let history_query: RwSignal<String> = create_rw_signal(String::new());
        let history_hits: RwSignal<Option<Vec<phazeai_core::ContentHit>>> = create_rw_signal(None);
        let search_gen: RwSignal<u64> = create_rw_signal(0);
        create_effect(move |_| {
            let q = history_query.get();
            let gen = search_gen.get_untracked().wrapping_add(1);
            search_gen.set(gen);
            if q.trim().is_empty() {
                history_hits.set(None);
                return;
            }
            floem::action::exec_after(std::time::Duration::from_millis(250), move |_| {
                if search_gen.get_untracked() != gen {
                    return;
                }
                let scope = floem::reactive::Scope::new();
                let done = floem::ext_event::create_ext_action(
                    scope,
                    move |hits: Vec<phazeai_core::ContentHit>| {
                        if search_gen.get_untracked() == gen {
                            history_hits.set(Some(hits));
                        }
                        scope.dispose();
                    },
                );
                std::thread::spawn(move || {
                    let hits = ConversationStore::new()
                        .and_then(|store| store.search_content(&q, 50))
                        .unwrap_or_default();
                    done(hits);
                });
            });
        });
        let search_box = text_input(history_query)
            .placeholder("Search past chats")
            .style(move |s| {
                let p = theme.get().palette;
                s.width_full()
                    .font_size(12.0)
                    .padding_horiz(8.0)
                    .padding_vert(4.0)
                    .border(1.0)
                    .border_radius(4.0)
                    .border_color(p.glass_border)
                    .background(p.bg_deep)
                    .color(p.text_primary)
            });
        let no_hits = label(|| "No past chats mention that.").style(move |s| {
            let shown = history_hits.get().is_some_and(|h| h.is_empty());
            s.font_size(11.0)
                .padding(10.0)
                .color(theme.get().palette.text_muted)
                .apply_if(!shown, |s| s.display(floem::style::Display::None))
        });
        let list = dyn_stack(
            move || history_rows(history_items.get(), history_hits.get()),
            |row: &HistoryRow| (row.meta.id.clone(), row.subtitle.clone()),
            move |row: HistoryRow| {
                let HistoryRow { meta, subtitle } = row;
                let id_load = meta.id.clone();
                let id_del = meta.id.clone();
                let title = if meta.title.is_empty() {
                    "(untitled)".to_string()
                } else {
                    meta.title.clone()
                };
                let load_conv = load_conv.clone();
                let delete_conv = delete_conv.clone();
                let row_hov = create_rw_signal(false);
                let is_active = conversation_id.get_untracked() == meta.id;

                stack((
                    container(
                        stack((
                            label(move || title.clone()).style(move |s| {
                                s.font_size(12.0)
                                    .color(theme.get().palette.text_primary)
                                    .font_weight(floem::text::Weight::MEDIUM)
                            }),
                            label(move || subtitle.clone()).style(move |s| {
                                s.font_size(10.0).color(theme.get().palette.text_muted)
                            }),
                        ))
                        .style(|s| s.flex_col()),
                    )
                    .style(|s| s.flex_grow(1.0))
                    .on_click_stop(move |_| {
                        (load_conv)(id_load.clone());
                        // Found by a search: show where in that chat.
                        let q = history_query.get_untracked();
                        if !q.trim().is_empty() && conversation_id.get_untracked() == id_load {
                            find.open_on(q.trim());
                        }
                    }),
                    label(|| "×")
                        .style(move |s| {
                            s.font_size(16.0)
                                .color(theme.get().palette.text_muted)
                                .padding_horiz(10.0)
                                .cursor(floem::style::CursorStyle::Pointer)
                        })
                        .on_click_stop(move |_| (delete_conv)(id_del.clone())),
                ))
                .style(move |s| {
                    let p = &theme.get().palette;
                    s.items_center()
                        .width_full()
                        .padding_horiz(10.0)
                        .padding_vert(6.0)
                        .border_bottom(1.0)
                        .border_color(p.glass_border)
                        .background(if is_active {
                            p.accent_dim
                        } else if row_hov.get() {
                            p.bg_elevated
                        } else {
                            floem::peniko::Color::TRANSPARENT
                        })
                        .cursor(floem::style::CursorStyle::Pointer)
                })
                .on_event_stop(EventListener::PointerEnter, move |_| row_hov.set(true))
                .on_event_stop(EventListener::PointerLeave, move |_| row_hov.set(false))
            },
        )
        .style(|s| s.flex_col().width_full());

        container(
            stack((
                container(search_box).style(|s| s.width_full().padding(8.0)),
                no_hits,
                scroll(list).style(|s| s.height(220.0).width_full()),
            ))
            .style(|s| s.flex_col().width_full()),
        )
        .style(move |s| {
            let p = &theme.get().palette;
            s.width_full()
                .background(p.glass_bg)
                .border_bottom(1.0)
                .border_color(p.glass_border)
                .apply_if(!show_history.get(), |s| {
                    s.display(floem::style::Display::None)
                })
        })
    };

    // ── Diff review overlay ───────────────────────────────────────────────────
    // Appears between the message list and input bar while a file change is
    // pending approval. The agent is blocked on a oneshot until the user
    // clicks Approve or Reject.

    let diff_overlay = {
        // Helper: resolve the pending review with the given answer, then clear.
        let resolve = move |answer: DiffAnswer| {
            if let Some(slot) = diff_slot.get_untracked() {
                if let Ok(mut g) = slot.lock() {
                    if let Some(tx) = g.take() {
                        let _ = tx.send(answer);
                    }
                }
            }
            diff_path.set(String::new());
            diff_before.set(String::new());
            diff_after.set(String::new());
            diff_slot.set(None);
            diff_keep.set(Vec::new());
        };
        // Approve writes the hunks still marked kept (all of them, unless
        // some were undone).
        let resolve_approve = {
            let r = resolve;
            move || {
                let keep = diff_keep.get_untracked();
                r(if keep.iter().all(|k| *k) {
                    DiffAnswer::Approve
                } else {
                    DiffAnswer::Keep(keep)
                })
            }
        };
        let resolve_reject = {
            let r = resolve;
            move || r(DiffAnswer::Reject)
        };

        // The change as rows: unchanged lines (long runs folded) and each
        // hunk under a header whose button keeps or undoes it.
        let diff_lines_view = dyn_stack(
            move || {
                let before = diff_before.get();
                let after = diff_after.get();
                if before.is_empty() && after.is_empty() {
                    return vec![];
                }
                diff_view_rows(&before, &after)
            },
            |row: &DiffViewRow| row.key(),
            move |row: DiffViewRow| match row {
                DiffViewRow::Header { hunk, total, .. } => {
                    let kept = move || diff_keep.get().get(hunk).copied().unwrap_or(true);
                    stack((
                        label(move || {
                            let state = if kept() { "kept" } else { "undone" };
                            format!("Change {} of {total} · {state}", hunk + 1)
                        })
                        .style(move |s| {
                            s.font_size(11.0)
                                .color(theme.get().palette.text_muted)
                                .flex_grow(1.0)
                        }),
                        label(move || if kept() { "Undo" } else { "Keep" })
                            .style(move |s| {
                                let p = &theme.get().palette;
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
                                diff_keep.update(|keep| {
                                    if let Some(k) = keep.get_mut(hunk) {
                                        *k = !*k;
                                    }
                                });
                            }),
                    ))
                    .style(move |s| {
                        let p = &theme.get().palette;
                        s.flex_row()
                            .items_center()
                            .width_full()
                            .padding_horiz(8.0)
                            .padding_vert(3.0)
                            .margin_top(4.0)
                            .background(p.bg_elevated)
                    })
                    .into_any()
                }
                DiffViewRow::Line {
                    tag, text, hunk, ..
                } => {
                    let is_add = tag == '+';
                    let is_del = tag == '-';
                    // An undone hunk is shown faded: it will not be written.
                    let undone = move || {
                        hunk.is_some_and(|h| !diff_keep.get().get(h).copied().unwrap_or(true))
                    };
                    label(move || format!("{} {}", tag, text.trim_end_matches('\n')))
                        .style(move |s| {
                            let p = &theme.get().palette;
                            let faded = undone();
                            s.font_family("monospace".to_string())
                                .font_size(11.0)
                                .padding_horiz(8.0)
                                .padding_vert(1.0)
                                .width_full()
                                .color(if is_add && !faded {
                                    floem::peniko::Color::from_rgb8(130, 220, 130)
                                } else if is_del && !faded {
                                    floem::peniko::Color::from_rgb8(220, 120, 120)
                                } else {
                                    p.text_muted
                                })
                                .background(if faded {
                                    floem::peniko::Color::TRANSPARENT
                                } else if is_add {
                                    floem::peniko::Color::from_rgba8(0, 80, 0, 80)
                                } else if is_del {
                                    floem::peniko::Color::from_rgba8(80, 0, 0, 80)
                                } else {
                                    floem::peniko::Color::TRANSPARENT
                                })
                        })
                        .into_any()
                }
            },
        )
        .style(|s| s.flex_col().width_full());

        // Approve button
        let approve_btn = {
            let hov = create_rw_signal(false);
            container(
                label(move || {
                    let keep = diff_keep.get();
                    let kept = keep.iter().filter(|k| **k).count();
                    if kept == keep.len() {
                        "✓ Approve".to_string()
                    } else {
                        format!("✓ Apply {kept} of {}", keep.len())
                    }
                })
                .style(move |s| {
                    s.font_size(12.0)
                        .color(floem::peniko::Color::from_rgb8(40, 180, 40))
                        .font_weight(floem::text::Weight::MEDIUM)
                }),
            )
            .style(move |s| {
                let p = &theme.get().palette;
                s.padding_horiz(14.0)
                    .padding_vert(6.0)
                    .border(1.0)
                    .border_color(floem::peniko::Color::from_rgba8(40, 180, 40, 100))
                    .border_radius(6.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .background(if hov.get() {
                        floem::peniko::Color::from_rgba8(0, 80, 0, 80)
                    } else {
                        p.bg_deep.with_alpha(0.6)
                    })
            })
            .on_event_stop(EventListener::PointerEnter, move |_| hov.set(true))
            .on_event_stop(EventListener::PointerLeave, move |_| hov.set(false))
            .on_click_stop(move |_| (resolve_approve)())
        };

        // Reject button
        let reject_btn = {
            let hov = create_rw_signal(false);
            container(label(|| "✗ Reject").style(move |s| {
                s.font_size(12.0)
                    .color(floem::peniko::Color::from_rgb8(200, 80, 80))
                    .font_weight(floem::text::Weight::MEDIUM)
            }))
            .style(move |s| {
                let p = &theme.get().palette;
                s.padding_horiz(14.0)
                    .padding_vert(6.0)
                    .border(1.0)
                    .border_color(floem::peniko::Color::from_rgba8(200, 80, 80, 100))
                    .border_radius(6.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .background(if hov.get() {
                        floem::peniko::Color::from_rgba8(80, 0, 0, 80)
                    } else {
                        p.bg_deep.with_alpha(0.6)
                    })
            })
            .on_event_stop(EventListener::PointerEnter, move |_| hov.set(true))
            .on_event_stop(EventListener::PointerLeave, move |_| hov.set(false))
            .on_click_stop(move |_| (resolve_reject)())
        };

        let btn_row = stack((approve_btn, reject_btn)).style(|s| s.gap(8.0).items_center());

        container(
            stack((
                // Header bar: path + label
                container(
                    stack((
                        label(|| "Review change —").style(move |s| {
                            s.font_size(11.0).color(theme.get().palette.text_muted)
                        }),
                        label(move || {
                            let p = diff_path.get();
                            std::path::Path::new(&p)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or(&p)
                                .to_string()
                        })
                        .style(move |s| {
                            s.font_size(11.0)
                                .font_family("monospace".to_string())
                                .color(theme.get().palette.accent)
                        }),
                    ))
                    .style(|s| s.items_center().gap(6.0)),
                )
                .style(move |s| {
                    let p = &theme.get().palette;
                    s.padding_horiz(12.0)
                        .padding_vert(6.0)
                        .border_bottom(1.0)
                        .border_color(p.glass_border)
                        .width_full()
                }),
                // Scrollable diff body
                scroll(diff_lines_view).style(|s| s.width_full().max_height(240.0)),
                // Action buttons
                container(btn_row).style(move |s| {
                    let p = &theme.get().palette;
                    s.padding(10.0)
                        .border_top(1.0)
                        .border_color(p.glass_border)
                        .width_full()
                        .justify_end()
                }),
            ))
            .style(|s| s.flex_col().width_full()),
        )
        .style(move |s| {
            let p = &theme.get().palette;
            let visible = !diff_path.get().is_empty();
            s.width_full()
                .border_top(1.0)
                .border_color(p.glass_border)
                .background(p.bg_deep)
                .apply_if(!visible, |s| s.display(floem::style::Display::None))
        })
    };

    // ── Tool approval overlay ─────────────────────────────────────────────────
    // Shows for any non-file tool call when the agent wants approval.

    let tool_approval_overlay = {
        let resolve = move |approved: bool| {
            if let Some(slot) = approval_slot.get_untracked() {
                if let Ok(mut g) = slot.lock() {
                    if let Some(tx) = g.take() {
                        let _ = tx.send(approved);
                    }
                }
            }
            approval_tool.set(String::new());
            approval_params.set(String::new());
            approval_slot.set(None);
        };
        let resolve_allow = {
            let r = resolve;
            move || r(true)
        };
        let resolve_deny = {
            let r = resolve;
            move || r(false)
        };

        let allow_btn = {
            let hov = create_rw_signal(false);
            container(label(|| "✓ Allow").style(move |s| {
                s.font_size(12.0)
                    .color(floem::peniko::Color::from_rgb8(40, 180, 40))
                    .font_weight(floem::text::Weight::MEDIUM)
            }))
            .style(move |s| {
                let p = &theme.get().palette;
                s.padding_horiz(14.0)
                    .padding_vert(6.0)
                    .border(1.0)
                    .border_color(floem::peniko::Color::from_rgba8(40, 180, 40, 100))
                    .border_radius(6.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .background(if hov.get() {
                        floem::peniko::Color::from_rgba8(0, 80, 0, 80)
                    } else {
                        p.bg_deep.with_alpha(0.6)
                    })
            })
            .on_event_stop(EventListener::PointerEnter, move |_| hov.set(true))
            .on_event_stop(EventListener::PointerLeave, move |_| hov.set(false))
            .on_click_stop(move |_| (resolve_allow)())
        };

        let deny_btn = {
            let hov = create_rw_signal(false);
            container(label(|| "✗ Deny").style(move |s| {
                s.font_size(12.0)
                    .color(floem::peniko::Color::from_rgb8(200, 80, 80))
                    .font_weight(floem::text::Weight::MEDIUM)
            }))
            .style(move |s| {
                let p = &theme.get().palette;
                s.padding_horiz(14.0)
                    .padding_vert(6.0)
                    .border(1.0)
                    .border_color(floem::peniko::Color::from_rgba8(200, 80, 80, 100))
                    .border_radius(6.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .background(if hov.get() {
                        floem::peniko::Color::from_rgba8(80, 0, 0, 80)
                    } else {
                        p.bg_deep.with_alpha(0.6)
                    })
            })
            .on_event_stop(EventListener::PointerEnter, move |_| hov.set(true))
            .on_event_stop(EventListener::PointerLeave, move |_| hov.set(false))
            .on_click_stop(move |_| (resolve_deny)())
        };

        container(
            stack((
                // Header
                container(
                    stack((
                        label(|| "Allow tool:").style(move |s| {
                            s.font_size(11.0).color(theme.get().palette.text_muted)
                        }),
                        label(move || approval_tool.get()).style(move |s| {
                            s.font_size(12.0)
                                .font_weight(floem::text::Weight::BOLD)
                                .color(theme.get().palette.accent)
                        }),
                    ))
                    .style(|s| s.items_center().gap(6.0)),
                )
                .style(move |s| {
                    let p = &theme.get().palette;
                    s.padding_horiz(12.0)
                        .padding_vert(8.0)
                        .border_bottom(1.0)
                        .border_color(p.glass_border)
                        .width_full()
                }),
                // Params display (scrollable, monospace)
                scroll(label(move || approval_params.get()).style(move |s| {
                    s.font_size(11.0)
                        .font_family("monospace".to_string())
                        .color(theme.get().palette.text_secondary)
                        .padding(8.0)
                        .width_full()
                }))
                .style(|s| s.width_full().max_height(120.0)),
                // Buttons
                container(stack((allow_btn, deny_btn)).style(|s| s.gap(8.0).items_center())).style(
                    move |s| {
                        let p = &theme.get().palette;
                        s.padding(10.0)
                            .border_top(1.0)
                            .border_color(p.glass_border)
                            .width_full()
                            .justify_end()
                    },
                ),
            ))
            .style(|s| s.flex_col().width_full()),
        )
        .style(move |s| {
            let p = &theme.get().palette;
            let visible = !approval_tool.get().is_empty();
            s.width_full()
                .border_top(1.0)
                .border_color(p.glass_border)
                .background(p.bg_deep)
                .apply_if(!visible, |s| s.display(floem::style::Display::None))
        })
    };

    // ── Full panel ────────────────────────────────────────────────────────────

    stack((
        header,
        history_panel,
        super::chat_find::find_bar(find, theme),
        mode_tabs,
        messages_scroll,
        diff_overlay,
        tool_approval_overlay,
        input_bar,
    ))
    // min_height(0): a flex item's minimum is otherwise its content, so a
    // long conversation or a tall review would make the panel, and with it
    // the window's column, taller than the window, pushing the input bar
    // and the status bar off the bottom.
    .style(move |s| s.flex_col().width_full().height_full().min_height(0.0))
    // Ctrl+F (Cmd+F) anywhere in the chat opens its search.
    .on_event(EventListener::KeyDown, move |e| {
        if let Event::KeyDown(ke) = e {
            if super::chat_find::is_find_shortcut(&ke.key.logical_key, ke.modifiers) {
                find.open.set(true);
                return floem::event::EventPropagation::Stop;
            }
        }
        floem::event::EventPropagation::Continue
    })
}

#[cfg(test)]
mod tests {
    use super::{
        chat_system_prompt, compaction_after_run, expand_file_mentions, rebuild_history,
        shape_retry_prior_messages, AiMode, ChatMessage, ChatPromptParts, ChatRole,
        CompactionState,
    };
    use super::{diff_view_rows, DiffViewRow};
    use super::{load_picked_images, merge_picked, strip_pictures_note, with_pictures_note};
    use phazeai_core::context::system_prompt::instructions_allowance;

    /// The chat's prompt for a folder that is not a git repository.
    fn prompt_for(
        root: &std::path::Path,
        rules: &[phazeai_core::context::system_prompt::Instructions],
        skill: Option<&phazeai_core::Skill>,
        hint: &str,
        menu: &str,
        budget: usize,
    ) -> String {
        chat_system_prompt(
            ChatPromptParts {
                workspace_root: root,
                project_rules: rules,
                active_skill: skill,
                mode_hint: hint,
                skills_menu: menu,
                git: (None, Vec::new()),
            },
            budget,
        )
    }

    #[test]
    fn a_long_skill_or_skill_menu_is_cut_to_its_share_of_a_small_budget() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let skills_dir = root.join(".phazeai").join("skills");
        std::fs::create_dir_all(&skills_dir).unwrap();
        let mut file = "---\nname: reviewer\ndescription: Reviews changes\n---\n\n".to_string();
        let mut n = 0;
        while file.len() < 20 * 1024 {
            n += 1;
            file.push_str(&format!(
                "Step {n:04}: check the change against the spec.\n"
            ));
        }
        let path = skills_dir.join("reviewer.md");
        std::fs::write(&path, &file).unwrap();
        let skills = phazeai_core::discover_skills(Some(&root));
        let skill = phazeai_core::find_skill(&skills, "reviewer").unwrap();
        let hint = AiMode::Debug.system_hint();
        // The core prompt and the folder, which every request starts with.
        let base = prompt_for(&root, &[], None, "", "", 200_000);

        // A cloud model's budget: the whole skill, then the mode hint.
        assert_eq!(
            prompt_for(&root, &[], Some(skill), hint, "ignored menu", 200_000),
            format!(
                "{base}\n\n# Active Expert Skill: reviewer\n\n{}\n\n{}",
                skill.body.trim_end(),
                hint.trim()
            )
        );

        // A local model's budget: the skill takes at most its share, cut at a
        // line, and the marker gives the skill file's own line numbers.
        let budget = 4_096;
        let base = prompt_for(&root, &[], None, "", "", budget);
        let prompt = prompt_for(&root, &[], Some(skill), "", "", budget);
        let skill_part = prompt.strip_prefix(&format!("{base}\n\n")).unwrap();
        assert!(
            skill_part.len() <= instructions_allowance(budget),
            "{} bytes",
            skill_part.len()
        );
        let shown = skill_part.matches("Step ").count();
        assert!(shown > 10, "only {shown} steps shown");
        // Front matter and a blank line take the file's first five lines.
        let next = 5 + shown + 1;
        let last = file.lines().count();
        assert!(
            skill_part.ends_with(&format!(
                "\n[... {p} is shortened here to fit this model's context budget: lines \
                 {next}-{last} are not shown. To read them, call read_file with \
                 {{\"path\": \"{p}\", \"offset\": {next}}}.]",
                p = path.display()
            )),
            "{}",
            &skill_part[skill_part.rfind("[... ").unwrap()..]
        );
        assert!(file
            .lines()
            .nth(next - 1)
            .unwrap()
            .starts_with(&format!("Step {:04}:", shown + 1)));

        // With no skill active, a long menu of skills is held to the same share.
        let menu: String = (0..500)
            .map(|i| format!("- **skill-{i}** (project) — does task number {i}\n"))
            .collect();
        let prompt = prompt_for(&root, &[], None, hint, &menu, budget);
        let menu_part = prompt
            .strip_prefix(&format!("{base}\n\n{}\n\n", hint.trim()))
            .unwrap();
        assert!(menu_part.len() <= instructions_allowance(budget));
        assert!(menu.starts_with(menu_part.split("[... ").next().unwrap()));
        assert!(
            menu_part.ends_with("of them are not shown.]"),
            "{menu_part}"
        );
    }

    #[test]
    fn the_chat_carries_the_projects_rules_before_the_skill() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        write("AGENTS.md", "Run the tests before saying a change works.\n");
        write("GEMINI.md", "Prefer small functions.\n");
        write(
            ".phazeai/skills/reviewer.md",
            "---\nname: reviewer\ndescription: Reviews changes\n---\n\nCheck the spec.\n",
        );
        let skills = phazeai_core::discover_skills(Some(&root));
        let skill = phazeai_core::find_skill(&skills, "reviewer").unwrap();
        let rules = phazeai_core::context::system_prompt::project_instructions(&root);
        let hint = AiMode::Plan.system_hint();

        let base = prompt_for(&root, &[], None, "", "", 200_000);
        let prompt = prompt_for(&root, &rules, Some(skill), hint, "", 200_000);
        let menu = format!(
            "# More project rules\nNot loaded. Before work one covers, read it with \
             read_file.\n- {}: rules written for Gemini CLI; may repeat the rules above\n",
            root.join("GEMINI.md").display()
        );
        assert!(
            prompt.starts_with(&format!(
                "{base}\n\n## Project-Specific Instructions\nRun the tests before saying a \
                 change works.\n\n\n---\n\n{menu}\n\n---\n\n# Active Expert Skill: \
                 reviewer\n\nCheck the spec."
            )),
            "{prompt}"
        );
        assert!(prompt.ends_with(hint.trim()), "{prompt}");

        // A small model's budget holds the rules and the skill to one share.
        let budget = 4_096;
        let base = prompt_for(&root, &[], None, "", "", budget);
        let prompt = prompt_for(&root, &rules, Some(skill), "", "", budget);
        assert!(prompt.len() - base.len() <= instructions_allowance(budget) + 2);
    }

    #[test]
    fn the_chat_gets_the_agents_core_prompt_with_the_folder_first_and_git_last() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(root.join("AGENTS.md"), "Keep functions short.\n").unwrap();
        let rules = phazeai_core::context::system_prompt::project_instructions(&root);
        let hint = AiMode::Ask.system_hint();
        let prompt = chat_system_prompt(
            ChatPromptParts {
                workspace_root: &root,
                project_rules: &rules,
                active_skill: None,
                mode_hint: hint,
                skills_menu: "- **reviewer** (project) — Reviews changes\n",
                git: (Some("main".into()), vec!["M src/lib.rs".into()]),
            },
            200_000,
        );

        // The CLI agent's prompt for the same folder, rules and git state:
        // the chat's starts the same way, so both agents work alike.
        let cli = phazeai_core::SystemPromptBuilder::new()
            .with_context_budget(200_000)
            .with_project_root(root.clone())
            .load_project_instructions()
            .build();
        assert!(prompt.starts_with(&cli), "{prompt}");
        assert!(prompt.starts_with("You are PhazeAI, a coding agent"));
        assert!(prompt.contains(&format!("- Working directory: {}\n", root.display())));
        assert!(prompt.contains("- Project type: Rust\n"), "{prompt}");

        // Then the parts that change with the mode and the skills, and the git
        // state last, as it changes with every edit.
        let rest = &prompt[cli.len()..];
        let hint_at = rest.find(hint.trim()).expect("the mode hint");
        let menu_at = rest
            .find("- **reviewer** (project)")
            .expect("the skills menu");
        let git_at = rest.find("## Git Status\n").expect("the git state");
        assert!(hint_at < menu_at && menu_at < git_at, "{rest}");
        assert!(
            prompt.ends_with("## Git Status\n- Git branch: main\n- Modified files: M src/lib.rs\n"),
            "{prompt}"
        );
    }

    #[test]
    fn mentions_of_denied_files_are_not_attached() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let write = |rel: &str, body: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        };
        write(".phazeai/privacy.toml", "deny = [\"private/**\"]\n");
        write("src/app.rs", "fn visible() {}");
        write("config/.env", "API_KEY=sk-live-123");
        write("private/plan.md", "acquisition target");

        let out = expand_file_mentions(
            "compare @src/app.rs with @config/.env and @private/plan.md",
            &root,
        );
        assert!(out.prompt.contains("fn visible() {}"));
        assert!(!out.prompt.contains("sk-live-123"), "{}", out.prompt);
        assert!(!out.prompt.contains("acquisition target"), "{}", out.prompt);
        assert!(out
            .prompt
            .contains("not attached: blocked by the built-in secrets list"));
        assert!(out
            .prompt
            .contains("not attached: blocked by .phazeai/privacy.toml"));
        assert_eq!(out.attached, vec![root.join("src/app.rs")]);
        let blocked: Vec<&str> = out.blocked.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(blocked, vec!["config/.env", "private/plan.md"]);

        // Only denied mentions: the note still reaches the model, no file content.
        let out = expand_file_mentions("what is in @config/.env?", &root);
        assert!(out.attached.is_empty());
        assert!(out.prompt.contains("not attached"));
        assert!(!out.prompt.contains("sk-live-123"));
    }

    /// A real 1x1 PNG.
    const PNG_1X1: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
        0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
        0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
        0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
        0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];

    #[test]
    fn a_mentioned_picture_is_sent_as_an_image_not_as_text() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("docs")).unwrap();
        std::fs::create_dir_all(root.join("private")).unwrap();
        std::fs::create_dir_all(root.join(".phazeai")).unwrap();
        std::fs::write(
            root.join(".phazeai/privacy.toml"),
            "deny = [\"private/**\"]\n",
        )
        .unwrap();
        std::fs::write(root.join("docs/bug.png"), PNG_1X1).unwrap();
        std::fs::write(root.join("private/mockup.png"), PNG_1X1).unwrap();
        std::fs::write(root.join("docs/fake.png"), "not a picture").unwrap();

        let out = expand_file_mentions("why does @docs/bug.png look off?", &root);
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.images[0].media_type, "image/png");
        assert_eq!(out.attached, vec![root.join("docs/bug.png")]);
        // The model is told which file the picture is, and gets no bytes as text.
        assert!(
            out.prompt.contains("`docs/bug.png` (picture attached)"),
            "{}",
            out.prompt
        );
        assert!(!out.prompt.contains("<file"), "{}", out.prompt);

        // A denied picture is never read, and a file that only looks like one
        // is refused with the reason.
        let out = expand_file_mentions("compare @private/mockup.png and @docs/fake.png", &root);
        assert!(out.images.is_empty());
        assert!(out.attached.is_empty());
        assert_eq!(out.blocked.len(), 1);
        assert_eq!(out.unreadable.len(), 1);
        assert!(
            out.prompt
                .contains("`docs/fake.png` (not attached: it isn't a PNG"),
            "{}",
            out.prompt
        );
    }

    #[test]
    fn picked_pictures_follow_the_privacy_policy() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(root.join("private")).unwrap();
        std::fs::create_dir_all(root.join(".phazeai")).unwrap();
        let root = root.canonicalize().unwrap();
        std::fs::write(
            root.join(".phazeai/privacy.toml"),
            "deny = [\"private/**\"]\n",
        )
        .unwrap();
        std::fs::write(root.join("private/secret.png"), PNG_1X1).unwrap();
        // A screenshot from outside the project, picked in the file dialog.
        let outside = dir.path().join("Screenshot.png");
        std::fs::write(&outside, PNG_1X1).unwrap();
        let notes = dir.path().join("notes.txt");
        std::fs::write(&notes, "hello").unwrap();

        let out = load_picked_images(
            &[outside.clone(), root.join("private/secret.png"), notes],
            &root,
        );
        assert_eq!(out.images.len(), 1);
        assert_eq!(out.attached, vec![outside]);
        let refused: Vec<&str> = out.refused.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(refused, vec!["secret.png", "notes.txt"]);
        assert!(
            out.refused[0].1.contains("privacy.toml"),
            "{:?}",
            out.refused
        );
    }

    #[test]
    fn picking_more_pictures_skips_repeats_and_stops_at_the_limit() {
        let p = |n: usize| std::path::PathBuf::from(format!("/shots/{n}.png"));
        let max = phazeai_core::llm::image::MAX_IMAGES_PER_MESSAGE;
        let (kept, dropped) = merge_picked(&[p(0)], vec![p(0), p(1)]);
        assert_eq!((kept, dropped), (vec![p(0), p(1)], 0));
        let (kept, dropped) = merge_picked(&[], (0..max + 3).map(p).collect());
        assert_eq!((kept.len(), dropped), (max, 3));
    }

    #[test]
    fn the_pictures_line_is_shown_and_left_out_when_retrying() {
        let img = phazeai_core::llm::ImageInput::from_bytes(PNG_1X1).unwrap();
        let shown = with_pictures_note("why is it cut off?", &[img.clone(), img]);
        assert_eq!(shown, "why is it cut off?\n\n[Pictures: PNG 1x1, PNG 1x1]");
        assert_eq!(strip_pictures_note(&shown), "why is it cut off?");
        assert_eq!(with_pictures_note("plain", &[]), "plain");
        assert_eq!(strip_pictures_note("plain"), "plain");
        // A message that merely contains the words is left alone.
        let typed = "see below\n\n[Pictures: none\nmore text";
        assert_eq!(strip_pictures_note(typed), typed);
    }

    fn msg(role: ChatRole, content: &str, loading: bool, is_error: bool) -> ChatMessage {
        ChatMessage {
            role,
            content: content.to_string(),
            loading,
            is_error,
        }
    }

    #[test]
    fn shape_retry_drops_trailing_assistant_and_tool_messages() {
        let messages = vec![
            msg(ChatRole::User, "u1", false, false),
            msg(ChatRole::Assistant, "a1", false, false),
            msg(ChatRole::User, "u2", false, false),
            msg(ChatRole::Tool, "tool", false, false),
            msg(ChatRole::Assistant, "Error: timeout", false, true),
        ];

        let shaped = shape_retry_prior_messages(&messages, "u2");
        assert_eq!(shaped.len(), 2);
        assert_eq!(shaped[0].content, "u1");
        assert_eq!(shaped[1].content, "a1");
    }

    #[test]
    fn shape_retry_handles_pending_user_bubble() {
        let messages = vec![
            msg(ChatRole::User, "u1", false, false),
            msg(ChatRole::Assistant, "a1", false, false),
            msg(ChatRole::User, "u2", false, false),
        ];

        let shaped = shape_retry_prior_messages(&messages, "u2");
        assert_eq!(shaped.len(), 2);
        assert_eq!(shaped[0].content, "u1");
        assert_eq!(shaped[1].content, "a1");
    }

    #[test]
    fn shape_retry_keeps_history_when_retrying_older_user() {
        let messages = vec![
            msg(ChatRole::User, "u1", false, false),
            msg(ChatRole::Assistant, "a1", false, false),
            msg(ChatRole::User, "u2", false, false),
            msg(ChatRole::Assistant, "a2", false, false),
        ];

        let shaped = shape_retry_prior_messages(&messages, "u1");
        assert_eq!(shaped.len(), 3);
        assert_eq!(shaped[0].content, "u1");
        assert_eq!(shaped[1].content, "a1");
        assert_eq!(shaped[2].content, "u2");
    }

    /// A typical UI list: welcome bubble, two finished turns (one with a tool
    /// card and a dismissed-able error), a pending user turn.
    fn ui_messages() -> Vec<ChatMessage> {
        vec![
            msg(ChatRole::Assistant, "Welcome", false, false), // 0
            msg(ChatRole::User, "u1", false, false),           // 1
            msg(ChatRole::Assistant, "a1", false, false),      // 2
            msg(ChatRole::User, "u2", false, false),           // 3
            msg(ChatRole::Tool, "read_file: ok", false, false), // 4
            msg(ChatRole::Assistant, "Error: boom", false, true), // 5
            msg(ChatRole::Assistant, "a2", false, false),      // 6
            msg(ChatRole::User, "u3", false, false),           // 7
            msg(ChatRole::Assistant, "", true, false),         // 8 (loading)
        ]
    }

    #[test]
    fn rebuilt_history_skips_the_folded_prefix_and_seeds_the_summary() {
        let ui = ui_messages();

        // No compaction yet: every real user/assistant message, in order.
        let rebuilt = rebuild_history(Some("SYS"), &ui, "new question", None);
        assert_eq!(rebuilt.origins, vec![0, 1, 2, 3, 6, 7]);
        assert_eq!(rebuilt.history.summary(), None);
        assert_eq!(rebuilt.history.len(), 6);
        let sent = rebuilt.history.get_messages();
        assert_eq!(sent[0].content, "SYS");
        assert_eq!(sent[1].content, "Welcome");
        assert_eq!(sent[6].content, "u3");

        // A carried summary stands in for messages[..3]; the rest follow it.
        let state = CompactionState {
            summary: "**Goal**: the thing.".to_string(),
            folded: 3,
        };
        let rebuilt = rebuild_history(None, &ui, "new question", Some(&state));
        assert_eq!(rebuilt.origins, vec![3, 6, 7]);
        assert_eq!(rebuilt.history.summary(), Some("**Goal**: the thing."));
        let conv = rebuilt.history.get_conversation_messages();
        assert_eq!(conv.len(), 3);
        assert_eq!(conv[0].content, "u2");
        assert_eq!(conv[2].content, "u3");
        let sent = rebuilt.history.get_messages();
        assert_eq!(sent.len(), 4);
        assert!(sent[0].content.contains("**Goal**: the thing."));

        // A retry of u3: the pending user bubble is left to the agent.
        let rebuilt = rebuild_history(None, &ui[..8], "u3", Some(&state));
        assert_eq!(rebuilt.origins, vec![3, 6]);

        // A stale prefix longer than the list cannot panic.
        let stale = CompactionState {
            summary: "s".to_string(),
            folded: 50,
        };
        let rebuilt = rebuild_history(None, &ui, "x", Some(&stale));
        assert!(rebuilt.origins.is_empty());
        assert_eq!(rebuilt.history.len(), 0);
        assert_eq!(rebuilt.history.summary(), Some("s"));
    }

    #[test]
    fn compaction_state_maps_folded_history_back_to_ui_messages() {
        // The rebuilt history came from UI messages 0, 1, 2, 3, 6, 7 and the
        // run's own user message is UI message 9.
        let origins = [0, 1, 2, 3, 6, 7];

        // Nothing folded: keep whatever state was already held.
        assert_eq!(compaction_after_run(&origins, 9, 0, None), None);
        assert_eq!(compaction_after_run(&origins, 9, 0, Some("s")), None);

        // Three history messages folded: the first kept one (history index 3)
        // is UI message 3, so the summary covers messages[..3].
        assert_eq!(
            compaction_after_run(&origins, 9, 3, Some("s")),
            Some(CompactionState {
                summary: "s".to_string(),
                folded: 3,
            })
        );

        // Everything rebuilt was folded: the run's user message is the first
        // kept one, so the summary covers everything before it.
        assert_eq!(
            compaction_after_run(&origins, 9, 6, Some("s")),
            Some(CompactionState {
                summary: "s".to_string(),
                folded: 9,
            })
        );

        // Folding that left no summary cannot be carried.
        assert_eq!(compaction_after_run(&origins, 9, 3, None), None);
    }

    #[test]
    fn carried_summary_is_not_re_summarised_on_the_next_send() {
        // Turn 1 folds the first four history messages; turn 2 rebuilds from
        // the carried state and sends only what the summary doesn't cover.
        let mut ui = ui_messages();
        ui.truncate(8); // drop the loading bubble: the run is over
        let first = rebuild_history(None, &ui, "q1", None);
        assert_eq!(first.origins, vec![0, 1, 2, 3, 6, 7]);
        // The agent folded the first three (history 0..3 = UI 0, 1, 2) and
        // kept from u2, a user turn, as `compaction_point` guarantees.
        let state = compaction_after_run(&first.origins, 8, 3, Some("folded")).unwrap();
        assert_eq!(state.folded, 3);

        ui.push(msg(ChatRole::User, "q1", false, false)); // 8
        ui.push(msg(ChatRole::Assistant, "r1", false, false)); // 9
        let second = rebuild_history(None, &ui, "q2", Some(&state));
        assert_eq!(second.history.summary(), Some("folded"));
        let conv = second.history.get_conversation_messages();
        let contents: Vec<&str> = conv.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(contents, vec!["u2", "a2", "u3", "q1", "r1"]);
        assert_eq!(second.origins, vec![3, 6, 7, 8, 9]);
        // The kept part opens with a user turn, as providers require.
        assert_eq!(conv[0].role, phazeai_core::llm::Role::User);
    }

    #[test]
    fn the_review_puts_a_header_over_each_hunk_and_folds_long_unchanged_runs() {
        let before: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let after = before
            .replace("line 2\n", "line two\n")
            .replace("line 18\n", "line 18\nline 18b\n");
        let rows = diff_view_rows(&before, &after);

        let headers: Vec<_> = rows
            .iter()
            .filter_map(|r| match r {
                DiffViewRow::Header { hunk, total } => Some((*hunk, *total)),
                DiffViewRow::Line { .. } => None,
            })
            .collect();
        assert_eq!(headers, [(0, 2), (1, 2)]);
        let line = |tag: char| {
            rows.iter()
                .filter(|r| matches!(r, DiffViewRow::Line { tag: t, .. } if *t == tag))
                .count()
        };
        assert_eq!(line('-'), 1);
        assert_eq!(line('+'), 2);
        // Lines 3-18 between the hunks: 3 after the first, a fold, 3 before the second.
        assert_eq!(line('⋯'), 1);
        let folded = rows.iter().find_map(|r| match r {
            DiffViewRow::Line {
                tag: '⋯', text, ..
            } => Some(text.clone()),
            _ => None,
        });
        assert_eq!(folded.as_deref(), Some("10 unchanged lines"));
        // Line 1 before the first hunk and 19-20 after the last are shown.
        assert_eq!(line(' '), 1 + 3 + 3 + 2);
        // Every row has its own key, so the list can tell them apart.
        let mut keys: Vec<_> = rows.iter().map(DiffViewRow::key).collect();
        keys.sort();
        keys.dedup();
        assert_eq!(keys.len(), rows.len());
    }

    fn row(role: ChatRole, content: &str, loading: bool) -> ChatMessage {
        ChatMessage {
            role,
            content: content.to_string(),
            loading,
            is_error: false,
        }
    }

    /// A run that calls two tools at once, then answers: the tool rows sit
    /// above the reply, each finishes under its own name in any order, and
    /// the reply is still the last message for the text and the end of run.
    #[test]
    fn tool_rows_go_above_the_reply_and_finish_by_name() {
        use super::{apply_tool_result, push_tool_start, settle_tool_rows};
        let mut list = vec![
            row(ChatRole::User, "is it correct?", false),
            row(ChatRole::Assistant, "", true),
        ];
        push_tool_start(&mut list, "read_file");
        push_tool_start(&mut list, "grep");
        assert_eq!(list.len(), 4);
        assert!(list[3].role == ChatRole::Assistant && list[3].loading);

        // grep finishes first.
        apply_tool_result(&mut list, "grep", "1 match");
        apply_tool_result(&mut list, "read_file", "12 lines");
        assert_eq!(list[1].content, "read_file: 12 lines");
        assert_eq!(list[2].content, "grep: 1 match");
        assert!(!list[1].loading && !list[2].loading);
        assert!(list.last().unwrap().role == ChatRole::Assistant);

        // A row whose result never came is not left "running".
        push_tool_start(&mut list, "bash");
        settle_tool_rows(&mut list);
        let bash = list.iter().find(|m| m.content.starts_with("bash")).unwrap();
        assert_eq!(bash.content, "bash: did not finish");
        assert!(!bash.loading);
    }

    /// Without a reply waiting (e.g. after an error), a tool row is appended.
    #[test]
    fn tool_row_without_a_pending_reply_is_appended() {
        let mut list = vec![row(ChatRole::User, "hi", false)];
        super::push_tool_start(&mut list, "grep");
        assert_eq!(list.len(), 2);
        assert!(list[1].role == ChatRole::Tool);
    }

    /// The list key changes whenever a row would draw differently, so the
    /// streamed reply and the end of loading reach the screen.
    #[test]
    fn history_shows_recent_chats_or_what_a_search_found() {
        use super::history_rows;
        use phazeai_core::{ContentHit, ConversationMetadata};
        let meta = |id: &str, title: &str| ConversationMetadata {
            id: id.into(),
            title: title.into(),
            created_at: "2026-12-14".into(),
            updated_at: "2026-12-15".into(),
            message_count: 4,
            model: "m".into(),
            project_dir: None,
        };
        let recent = history_rows(vec![meta("a", "Parser")], None);
        assert_eq!(recent[0].subtitle, "4 msgs · 2026-12-15");
        let found = history_rows(
            vec![meta("a", "Parser")],
            Some(vec![
                ContentHit {
                    meta: meta("b", "Lexer"),
                    matches: 2,
                    snippet: "…skips tabs…".into(),
                },
                ContentHit {
                    meta: meta("c", "Lexer notes"),
                    matches: 0,
                    snippet: "Lexer notes".into(),
                },
            ]),
        );
        let ids: Vec<&str> = found.iter().map(|r| r.meta.id.as_str()).collect();
        assert_eq!(ids, ["b", "c"], "a search shows only what it found");
        assert_eq!(found[0].subtitle, "2 messages · …skips tabs…");
        assert_eq!(found[1].subtitle, "title · Lexer notes");
        assert!(history_rows(vec![meta("a", "x")], Some(vec![])).is_empty());
    }

    #[test]
    fn row_key_changes_when_the_message_changes() {
        use super::row_key;
        let loading = row(ChatRole::Assistant, "", true);
        let partial = row(ChatRole::Assistant, "It adds", true);
        let done = row(ChatRole::Assistant, "It adds", false);
        assert_ne!(row_key(2, &loading, true), row_key(2, &partial, true));
        assert_ne!(row_key(2, &partial, true), row_key(2, &done, true));
        assert_ne!(row_key(2, &done, true), row_key(2, &done, false));
        assert_eq!(row_key(2, &done, true), row_key(2, &done.clone(), true));
    }
}
