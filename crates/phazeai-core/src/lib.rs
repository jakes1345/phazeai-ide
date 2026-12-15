pub mod agent;
pub mod agent_event;
pub mod analysis;
pub mod browser;
pub mod btw;
pub mod checkpoint;
pub mod code_review;
pub mod companion;
pub mod config;
pub mod constants;
pub mod context;
pub mod cost;
pub mod dap;
pub mod design;
pub mod error;
pub mod ext_host;
pub mod fim;
pub mod fim_memory;
pub mod git;
pub mod hooks;
pub mod llm;
pub mod local_ai;
pub mod lsp;
pub mod mcp;
pub mod next_edit;
pub mod permissions;
pub mod privacy;
pub mod process;
pub mod project;
pub mod remote;
pub mod review;
pub mod schedule;
pub mod search;
pub mod skills;
pub mod syntax;
pub mod telemetry;
pub mod text;
pub mod tools;
pub mod updater;
pub mod worktree;

pub mod debug_ndjson;

// Re-export key types
pub use agent::{
    Agent, AgentResponse, ApprovalFn, DiffAnswer, DiffHookFn, SubagentConfig,
    DEFAULT_MAX_ITERATIONS, READ_ONLY_REFUSAL, RUN_PLAN_PROMPT,
};
pub use agent_event::{cleared_summary, AgentEvent};
pub use checkpoint::{Checkpoints, RunChange, UndoReport};
pub use config::Settings;
pub use context::{
    collect_git_info, ContentHit, ContextBuilder, ConversationHistory, ConversationMetadata,
    ConversationStore, ProjectType, RepoMapGenerator, SavedConversation, SavedMessage,
    SystemPromptBuilder,
};
pub use error::PhazeError;
pub use llm::{
    LlmClient, LlmResponse, LocalDiscovery, Message, ModelInfo, ProviderId, ProviderRegistry, Role,
    StreamEvent, UsageTracker,
};
pub use lsp::{LspClient, LspEvent, LspManager};
pub use permissions::{Decision, Permissions};
pub use search::{BuildIndexTool, CodeSearch, CodeSearchTool};
pub use skills::{discover_skills, find_skill, skills_menu_block, Skill, SkillSource};
pub use tools::{Tool, ToolDefinition, ToolRegistry, ToolResult};
