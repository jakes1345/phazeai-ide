use std::path::PathBuf;

use floem::reactive::RwSignal;
use phazeai_core::next_edit::Prediction;

/// A predicted next edit offered for Tab (`phazeai_core::next_edit`), in the
/// file at `path`, starting on 0-based `line`.
#[derive(Clone, Debug, PartialEq)]
pub struct NextEditShown {
    pub path: PathBuf,
    pub line: usize,
    pub prediction: Prediction,
}

/// The next edit an editor offers, and the one Tab asked it to make.
#[derive(Clone, Copy)]
pub struct NextEditState {
    pub shown: RwSignal<Option<NextEditShown>>,
    pub apply: RwSignal<Option<NextEditShown>>,
}

#[derive(Clone)]
pub struct AiState {
    pub provider: RwSignal<String>,
    pub model: RwSignal<String>,
    pub thinking: RwSignal<bool>,
    pub ghost_text: RwSignal<Option<String>>,
    /// The next edit offered after a change, for Tab.
    pub next_edit: NextEditState,
    pub pending_chat_inject: RwSignal<Option<String>>,
    pub inline_edit_open: RwSignal<bool>,
    pub inline_edit_query: RwSignal<String>,
    /// Tokens and cost of every chat model call this session, counted as
    /// each call reports them.
    pub token_meter: RwSignal<phazeai_core::cost::Meter>,
}
