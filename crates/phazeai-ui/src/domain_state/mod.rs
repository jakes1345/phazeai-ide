pub mod ai;
pub mod editor;
pub mod project;
pub mod workbench;

use crate::theme::PhazeTheme;
use floem::reactive::RwSignal;

pub use ai::{AiState, NextEditShown, NextEditState};
pub use editor::{EditorPrefs, EditorState};
pub use project::ProjectState;
pub use workbench::{SearchResult, WorkbenchState};

/// The root IDE state, decomposed into logical sub-states.
#[derive(Clone)]
pub struct IdeState {
    pub workbench: WorkbenchState,
    pub editor: EditorState,
    pub ai: AiState,
    pub project: ProjectState,
}

impl IdeState {
    pub fn theme(&self) -> RwSignal<PhazeTheme> {
        self.workbench.theme
    }
}
