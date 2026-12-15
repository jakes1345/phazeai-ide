//! LSP bridge — runs LspManager in a background tokio thread and exposes:
//! - a command sender (UI → LSP, sync-safe)
//! - a reactive diagnostics signal (LSP → UI, all open files merged)
//! - a reactive completions signal (LSP → UI, latest completion list)
//!
//! **Must be started from within a Floem reactive scope** (window callback),
//! because `create_signal_from_channel` and `create_effect` are reactive.

use std::collections::HashMap;
use std::path::PathBuf;

use floem::ext_event::create_signal_from_channel;
use floem::reactive::{create_effect, create_rw_signal, RwSignal, SignalGet, SignalUpdate};
use phazeai_core::{LspEvent, LspManager};
use tokio::sync::mpsc;

// ── Public types ──────────────────────────────────────────────────────────────

/// Commands sent from the UI (sync) to the LSP background thread.
/// `UnboundedSender::send()` is safe from any thread without a runtime.
#[derive(Debug)]
pub enum LspCommand {
    /// File was opened / active tab changed — send textDocument/didOpen.
    OpenFile { path: PathBuf, text: String },
    /// File content changed — debounced 300 ms before forwarding did_change.
    ChangeFile {
        path: PathBuf,
        text: String,
        version: i32,
    },
    /// Request completions at a cursor position — triggers Completions event.
    RequestCompletions { path: PathBuf, line: u32, col: u32 },
    /// Request go-to-definition at cursor position.
    RequestDefinition { path: PathBuf, line: u32, col: u32 },
    /// Request hover documentation at cursor position.
    RequestHover { path: PathBuf, line: u32, col: u32 },
    /// Request signature help (textDocument/signatureHelp) at cursor position.
    RequestSignatureHelp { path: PathBuf, line: u32, col: u32 },
    /// Request all references at cursor position (Shift+F12).
    RequestReferences { path: PathBuf, line: u32, col: u32 },
    /// Request code actions / quick-fixes at cursor position (Ctrl+.).
    RequestCodeActions { path: PathBuf, line: u32, col: u32 },
    /// Rename the symbol under cursor across the workspace (F2).
    RequestRename {
        path: PathBuf,
        line: u32,
        col: u32,
        new_name: String,
        workspace_root: PathBuf,
    },
    /// Request all symbols in the current document (outline, Ctrl+Shift+O).
    RequestDocumentSymbols { path: PathBuf },
    /// File was saved — send textDocument/didSave notification to LSP server.
    SaveFile { path: PathBuf },
    /// Request workspace-wide symbol search (Ctrl+T). Query is the filter string.
    RequestWorkspaceSymbols { query: String },
    /// Request peek definition (Alt+F12) — like go-to-def but returns source lines.
    RequestPeekDefinition { path: PathBuf, line: u32, col: u32 },
    /// Request code lens for the current file (textDocument/codeLens).
    RequestCodeLens { path: PathBuf },
    /// Request go-to-implementation at cursor position (Ctrl+F12).
    RequestImplementation { path: PathBuf, line: u32, col: u32 },
    /// Request LSP folding ranges for the current file (textDocument/foldingRange).
    RequestFoldingRanges { path: PathBuf },
    /// Organize imports on save using LSP textDocument/codeAction source.organizeImports.
    OrganizeImports { path: PathBuf },
    /// Request inlay hints for a visible range of a file (textDocument/inlayHint).
    RequestInlayHints {
        path: PathBuf,
        start_line: u32,
        end_line: u32,
    },
    /// Graceful shutdown.
    Shutdown,
}

/// An inlay hint (type annotation, parameter name, etc.) for inline display.
#[derive(Debug, Clone)]
pub struct InlayHintEntry {
    /// 0-based line the hint appears on.
    pub line: u32,
    /// 0-based column (byte offset within the line) after which the hint is shown.
    pub col: u32,
    /// Text to display, e.g. ": i32" or "name: ".
    pub label: String,
}

/// Per-file results (inlay hints, code lenses): each editor pane shows the
/// entries of the file it has open, so a split pane and the main pane never
/// show each other's.
pub type PerFile<T> = HashMap<PathBuf, Vec<T>>;

/// The most files whose hints or lenses are kept at once.
const PER_FILE_CAP: usize = 128;

/// Store `entries` as `path`'s (replacing its old ones), keeping at most
/// [`PER_FILE_CAP`] files.
pub fn remember<T>(map: &mut PerFile<T>, path: PathBuf, entries: Vec<T>) {
    if map.len() >= PER_FILE_CAP && !map.contains_key(&path) {
        if let Some(old) = map.keys().next().cloned() {
            map.remove(&old);
        }
    }
    map.insert(path, entries);
}

/// The entries for `file` (none when no file is open or none arrived yet).
pub fn for_file<T: Clone>(map: &PerFile<T>, file: Option<&std::path::Path>) -> Vec<T> {
    file.and_then(|f| map.get(f)).cloned().unwrap_or_default()
}

/// A code lens entry attached to a specific line.
#[derive(Debug, Clone)]
pub struct CodeLensEntry {
    /// 1-based line number the lens appears on.
    pub line: u32,
    /// Display label (e.g. "2 references", "Run test").
    pub label: String,
}

/// A symbol entry from the document symbol outline.
#[derive(Debug, Clone)]
pub struct SymbolEntry {
    pub name: String,
    pub kind: String, // "fn", "struct", "impl", "trait", "mod", etc.
    /// 1-based line number.
    pub line: u32,
    /// Nesting depth (0 = top-level).
    pub depth: u32,
    /// The file the symbol is in, for workspace-wide results; `None` for a
    /// document outline (the symbol is in the open file).
    pub path: Option<PathBuf>,
}

/// Parsed signature help result returned by the LSP server.
#[derive(Debug, Clone)]
pub struct SignatureHelpResult {
    /// The full label of the active signature (e.g. `fn foo(a: i32, b: &str)`).
    pub label: String,
    /// Index of the currently-active parameter (0-based).
    pub active_param: usize,
    /// Labels of individual parameters extracted from the signature.
    pub params: Vec<String>,
}

/// A go-to-definition result (first location only; LSP may return multiple).
#[derive(Debug, Clone)]
pub struct DefinitionResult {
    pub path: PathBuf,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column.
    pub col: u32,
}

/// A single find-references result entry.
#[derive(Debug, Clone)]
pub struct ReferenceEntry {
    pub path: PathBuf,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column.
    pub col: u32,
}

/// A code action / quick-fix offered by the LSP server (or generated locally).
#[derive(Debug, Clone)]
pub struct CodeAction {
    pub title: String,
    pub kind: String,
    /// Edits to apply: list of `(file_path, new_full_content)`.
    /// Empty means the action is handled procedurally (e.g. "Format Document").
    pub edit: Option<Vec<(PathBuf, String)>>,
}

/// Diagnostic severity (mirrors LSP spec without pulling in lsp-types at call sites).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagSeverity {
    Error,
    Warning,
    Info,
    Hint,
}

/// A single diagnostic entry, flattened for UI display.
#[derive(Debug, Clone)]
pub struct DiagEntry {
    pub path: PathBuf,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column.
    pub col: u32,
    pub message: String,
    pub severity: DiagSeverity,
}

/// A single completion item, simplified from lsp_types::CompletionItem.
#[derive(Debug, Clone)]
pub struct CompletionEntry {
    /// The text shown in the popup (method/field/keyword name).
    pub label: String,
    /// The text to insert (may include snippets; falls back to label).
    pub insert_text: String,
    /// Optional short description shown next to the label.
    pub detail: Option<String>,
}

/// The completions the popup shows for `filter`: indices into `items` of
/// every entry whose label contains the filter, in any case (all of them for
/// an empty filter). The popup, its arrow keys and Enter all use this list.
pub fn matching_completions(items: &[CompletionEntry], filter: &str) -> Vec<usize> {
    let f = filter.to_lowercase();
    items
        .iter()
        .enumerate()
        .filter(|(_, e)| f.is_empty() || e.label.to_lowercase().contains(&f))
        .map(|(i, _)| i)
        .collect()
}

/// The completion selected after one step `down` (or up) from `selected`,
/// an index into `items`, among the ones `filter` shows. Stops at either end;
/// a selection the filter hides moves to the first match. `None` when nothing
/// matches.
pub fn step_completion(
    items: &[CompletionEntry],
    filter: &str,
    selected: usize,
    down: bool,
) -> Option<usize> {
    let shown = matching_completions(items, filter);
    let last = shown.len().checked_sub(1)?;
    let cur = shown.iter().position(|&i| i == selected);
    let next = match (cur, down) {
        (None, _) => 0,
        (Some(c), true) => (c + 1).min(last),
        (Some(c), false) => c.saturating_sub(1),
    };
    Some(shown[next])
}

// ── Bridge result struct ──────────────────────────────────────────────────────

/// All reactive signals produced by the LSP bridge.
pub struct LspBridgeSignals {
    pub cmd_tx: mpsc::UnboundedSender<LspCommand>,
    pub diagnostics: RwSignal<Vec<DiagEntry>>,
    pub completions: RwSignal<Vec<CompletionEntry>>,
    pub goto_definition: RwSignal<Option<DefinitionResult>>,
    pub hover_text: RwSignal<Option<String>>,
    pub references: RwSignal<Vec<ReferenceEntry>>,
    pub code_actions: RwSignal<Vec<CodeAction>>,
    pub sig_help: RwSignal<Option<SignatureHelpResult>>,
    pub doc_symbols: RwSignal<Vec<SymbolEntry>>,
    pub workspace_symbols: RwSignal<Vec<SymbolEntry>>,
    pub lsp_progress: RwSignal<Option<String>>,
    pub peek_def_lines: RwSignal<Vec<String>>,
    pub code_lens: RwSignal<PerFile<CodeLensEntry>>,
    pub folding_ranges: RwSignal<Vec<(u32, u32)>>,
    pub inlay_hints: RwSignal<PerFile<InlayHintEntry>>,
}

// ── Bridge entry point ────────────────────────────────────────────────────────

/// Start the LSP bridge.
///
/// Returns an `LspBridgeSignals` struct with all reactive signals.
///
/// **Call from within a Floem reactive scope.**
pub fn start_lsp_bridge(workspace_root: PathBuf) -> LspBridgeSignals {
    let (lsp_cmd_tx, mut lsp_cmd_rx) = mpsc::unbounded_channel::<LspCommand>();

    // Diagnostics: bridge → Floem (sync_channel consumed by create_signal_from_channel)
    let (diag_tx, diag_rx) = std::sync::mpsc::sync_channel::<Vec<DiagEntry>>(16);
    // Completions: bridge → Floem
    let (comp_tx, comp_rx) = std::sync::mpsc::sync_channel::<Vec<CompletionEntry>>(8);
    // Definition: bridge → Floem
    let (def_tx, def_rx) = std::sync::mpsc::sync_channel::<DefinitionResult>(4);
    // Hover: bridge → Floem
    let (hover_tx, hover_rx) = std::sync::mpsc::sync_channel::<String>(4);
    // References: bridge → Floem
    let (refs_tx, refs_rx) = std::sync::mpsc::sync_channel::<Vec<ReferenceEntry>>(4);
    // Code actions: bridge → Floem
    let (actions_tx, actions_rx) = std::sync::mpsc::sync_channel::<Vec<CodeAction>>(4);
    // Signature help: bridge → Floem
    let (sig_tx, sig_rx) = std::sync::mpsc::sync_channel::<SignatureHelpResult>(4);
    // Document symbols: bridge → Floem
    let (syms_tx, syms_rx) = std::sync::mpsc::sync_channel::<Vec<SymbolEntry>>(4);
    // Workspace symbols: bridge → Floem
    let (ws_syms_tx, ws_syms_rx) = std::sync::mpsc::sync_channel::<Vec<SymbolEntry>>(4);
    // LSP progress: bridge → Floem (None = idle, Some("msg") = in progress)
    let (progress_tx, progress_rx) = std::sync::mpsc::sync_channel::<Option<String>>(8);
    // Peek definition lines: bridge → Floem
    let (peek_tx, peek_rx) = std::sync::mpsc::sync_channel::<Vec<String>>(4);
    // Code lens entries: bridge → Floem
    let (code_lens_tx, code_lens_rx) =
        std::sync::mpsc::sync_channel::<(PathBuf, Vec<CodeLensEntry>)>(4);
    // Folding ranges: bridge → Floem (start_line, end_line pairs, 0-based)
    let (fold_ranges_tx, fold_ranges_rx) = std::sync::mpsc::sync_channel::<Vec<(u32, u32)>>(4);
    // Inlay hints: bridge → Floem
    let (inlay_tx, inlay_rx) = std::sync::mpsc::sync_channel::<(PathBuf, Vec<InlayHintEntry>)>(4);

    std::thread::spawn(move || {
        let rt = match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                tracing::error!(target: "phazeai_ui::lsp", "failed to build LSP runtime: {e}");
                return;
            }
        };

        rt.block_on(async move {
            let (event_tx, mut event_rx) =
                tokio::sync::mpsc::unbounded_channel::<LspEvent>();
            let ws_root_for_refs = workspace_root.clone();
            let mut manager = LspManager::new(workspace_root, event_tx.clone());

            // uri → diagnostics (merged across all open files)
            let mut all_diags: HashMap<String, Vec<DiagEntry>> = HashMap::new();

            // Debounce state for ChangeFile: latest pending change + deadline.
            // The `sleep_until` arm only fires when `pending_change.is_some()`.
            let debounce_ms = tokio::time::Duration::from_millis(300);
            let far_future   = tokio::time::Instant::now() + tokio::time::Duration::from_secs(86400);
            let mut pending_change: Option<(PathBuf, String, i32)> = None;
            let mut change_deadline = far_future;

            // Watchdog: poll for dead language servers every 5s.
            let mut watchdog = tokio::time::interval(tokio::time::Duration::from_secs(5));
            watchdog.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            loop {
                tokio::select! {
                    // ── Incoming command from the UI ─────────────────────────
                    cmd = lsp_cmd_rx.recv() => {
                        match cmd {
                            Some(LspCommand::OpenFile { path, text }) => {
                                if let Err(e) = manager.ensure_server_for_file(&path).await {
                                    tracing::debug!(target: "phazeai_ui::lsp", "no server for {}: {e}", path.display());
                                } else {
                                    manager.did_open(&path, &text);
                                }
                            }
                            Some(LspCommand::ChangeFile { path, text, version }) => {
                                // Buffer and debounce — reset deadline on every keystroke.
                                pending_change = Some((path, text, version));
                                change_deadline = tokio::time::Instant::now() + debounce_ms;
                            }
                            Some(LspCommand::RequestCompletions { path, line, col }) => {
                                // The server counts columns in UTF-16 units; `col` is a byte offset.
                                let col16 = lsp_column(&manager, pending_change.as_ref(), &path, line, col);
                                if let Some(client) = manager.client_for_file(&path).cloned() {
                                    let path2    = path.clone();
                                    let evt_tx   = event_tx.clone();
                                    tokio::spawn(async move {
                                        match client.completion(&path2, line, col16).await {
                                            Ok(items) => {
                                                let _ = evt_tx.send(LspEvent::Completions(items));
                                            }
                                            Err(e) => tracing::debug!(target: "phazeai_ui::lsp", "completion error: {e}")}
                                    });
                                }
                            }
                            Some(LspCommand::RequestDefinition { path, line, col }) => {
                                // The server counts columns in UTF-16 units; `col` is a byte offset.
                                let col16 = lsp_column(&manager, pending_change.as_ref(), &path, line, col);
                                if let Some(client) = manager.client_for_file(&path).cloned() {
                                    let path2  = path.clone();
                                    let evt_tx = event_tx.clone();
                                    tokio::spawn(async move {
                                        match client.goto_definition(&path2, line, col16).await {
                                            Ok(locs) => {
                                                let _ = evt_tx.send(LspEvent::Definition(locs));
                                            }
                                            Err(e) => tracing::debug!(target: "phazeai_ui::lsp", "definition error: {e}")}
                                    });
                                }
                            }
                            Some(LspCommand::RequestHover { path, line, col }) => {
                                // The server counts columns in UTF-16 units; `col` is a byte offset.
                                let col16 = lsp_column(&manager, pending_change.as_ref(), &path, line, col);
                                if let Some(client) = manager.client_for_file(&path).cloned() {
                                    let path2  = path.clone();
                                    let evt_tx = event_tx.clone();
                                    tokio::spawn(async move {
                                        match client.hover(&path2, line, col16).await {
                                            Ok(Some(hover)) => {
                                                let _ = evt_tx.send(LspEvent::Hover(Some(hover)));
                                            }
                                            Ok(None) => {}
                                            Err(e) => tracing::debug!(target: "phazeai_ui::lsp", "hover error: {e}")}
                                    });
                                }
                            }
                            Some(LspCommand::RequestSignatureHelp { path, line, col }) => {
                                // The server counts columns in UTF-16 units; `col` is a byte offset.
                                let col16 = lsp_column(&manager, pending_change.as_ref(), &path, line, col);
                                if let Some(client) = manager.client_for_file(&path).cloned() {
                                    let path2   = path.clone();
                                    let sig_tx2 = sig_tx.clone();
                                    tokio::spawn(async move {
                                        match client.signature_help(&path2, line, col16).await {
                                            Ok(Some(sh)) => {
                                                if let Some(result) = parse_signature_help(sh) {
                                                    let _ = sig_tx2.try_send(result);
                                                }
                                            }
                                            Ok(None) => {}
                                            Err(e) => tracing::debug!(target: "phazeai_ui::lsp", "signature_help error: {e}")}
                                    });
                                }
                            }
                            Some(LspCommand::RequestReferences { path, line, col }) => {
                                // The server counts columns in UTF-16 units; `col` is a byte offset.
                                let col16 = lsp_column(&manager, pending_change.as_ref(), &path, line, col);
                                // Try LSP first, fall back to ripgrep word-search.
                                if let Some(client) = manager.client_for_file(&path).cloned() {
                                    let path2      = path.clone();
                                    let evt_tx     = event_tx.clone();
                                    let ws_root2   = ws_root_for_refs.clone();
                                    tokio::spawn(async move {
                                        match client.find_references(&path2, line, col16).await {
                                            Ok(locs) if !locs.is_empty() => {
                                                let _ = evt_tx.send(LspEvent::References(locs));
                                            }
                                            _ => {
                                                // Fallback: ripgrep word at cursor
                                                let entries = ripgrep_references(&path2, line, col, &ws_root2);
                                                let _ = evt_tx.send(LspEvent::References(
                                                    entries.into_iter().filter_map(|e| {
                                                        use lsp_types::{Location, Range, Position};
                                                        let uri = phazeai_core::lsp::text::path_to_uri(&e.path).ok()?;
                                                        Some(Location {
                                                            uri,
                                                            range: Range {
                                                                start: Position { line: e.line.saturating_sub(1), character: e.col.saturating_sub(1) },
                                                                end:   Position { line: e.line.saturating_sub(1), character: e.col.saturating_sub(1) }}})
                                                    }).collect()
                                                ));
                                            }
                                        }
                                    });
                                } else {
                                    // No LSP server — use ripgrep directly
                                    let path2    = path.clone();
                                    let refs_tx2 = refs_tx.clone();
                                    let ws_root2 = ws_root_for_refs.clone();
                                    tokio::spawn(async move {
                                        let entries = ripgrep_references(&path2, line, col, &ws_root2);
                                        let _ = refs_tx2.send(entries);
                                    });
                                }
                            }
                            Some(LspCommand::RequestRename { path, line, col, new_name, workspace_root: ws }) => {
                                // The server counts columns in UTF-16 units; `col` is a byte offset.
                                let col16 = lsp_column(&manager, pending_change.as_ref(), &path, line, col);
                                // Try LSP workspace/rename; fall back to project-wide text replace.
                                let did_lsp = if let Some(client) = manager.client_for_file(&path).cloned() {
                                    let path2     = path.clone();
                                    let new_name2 = new_name.clone();
                                    let old_word2 = word_at_position(&path, line, col).unwrap_or_default();
                                    // Ask LSP for workspace edits; apply by rewriting files directly.
                                    match client.rename_symbol(&path2, line, col16, new_name2).await {
                                        Ok(Some(workspace_edit)) => {
                                            apply_workspace_edit(workspace_edit, &old_word2, &new_name);
                                            true
                                        }
                                        _ => false}
                                } else { false };

                                if !did_lsp {
                                    // Fallback: ripgrep-based whole-word replace across workspace
                                    let old_word = match word_at_position(&path, line, col) {
                                        Some(w) => w,
                                        None => continue};
                                    let refs = ripgrep_references(&path, line, col, &ws);
                                    // Collect unique file paths
                                    let mut files: Vec<PathBuf> = refs.iter().map(|r| r.path.clone()).collect();
                                    files.sort(); files.dedup();
                                    for file_path in files {
                                        if let Ok(content) = std::fs::read_to_string(&file_path) {
                                            // Replace whole-word occurrences
                                            let new_content = replace_whole_word(&content, &old_word, &new_name);
                                            if new_content != content {
                                                let _ = std::fs::write(&file_path, new_content);
                                            }
                                        }
                                    }
                                }
                            }
                            Some(LspCommand::RequestCodeActions { path, line, col }) => {
                                // The server counts columns in UTF-16 units; `col` is a byte offset.
                                let col16 = lsp_column(&manager, pending_change.as_ref(), &path, line, col);
                                let actions_tx2 = actions_tx.clone();
                                let path2 = path.clone();
                                let client_opt = manager.client_for_file(&path).cloned();
                                tokio::spawn(async move {
                                    // Try LSP textDocument/codeAction first
                                    if let Some(client) = client_opt {
                                        if let Ok(uri) = phazeai_core::lsp::text::path_to_uri(&path2) {
                                            let params = lsp_types::CodeActionParams {
                                                text_document: lsp_types::TextDocumentIdentifier { uri },
                                                range: lsp_types::Range {
                                                    start: lsp_types::Position { line, character: col16 },
                                                    end: lsp_types::Position { line, character: col16 }},
                                                context: lsp_types::CodeActionContext {
                                                    diagnostics: vec![],
                                                    only: None,
                                                    trigger_kind: None},
                                                work_done_progress_params: Default::default(),
                                                partial_result_params: Default::default()};
                                            if let Ok(lsp_actions) = client.code_action(params).await {
                                                if !lsp_actions.is_empty() {
                                                    let actions: Vec<CodeAction> = lsp_actions
                                                        .into_iter()
                                                        .map(|a| match a {
                                                            lsp_types::CodeActionOrCommand::CodeAction(ca) => {
                                                                let edit = ca.edit.map(|we| {
                                                                    // Flatten workspace edit into (path, content) pairs
                                                                    let mut edits = Vec::new();
                                                                    if let Some(changes) = we.changes {
                                                                        for (uri, text_edits) in changes {
                                                                            let fpath = uri_path(&uri);
                                                                            if let Ok(content) = std::fs::read_to_string(&fpath) {
                                                                                let mut new_content = content;
                                                                                // Apply edits in reverse order
                                                                                let mut sorted = text_edits;
                                                                                sorted.sort_by(|a, b| b.range.start.line.cmp(&a.range.start.line));
                                                                                for te in sorted {
                                                                                    let lines: Vec<&str> = new_content.lines().collect();
                                                                                    let sl = te.range.start.line as usize;
                                                                                    let sc = te.range.start.character as usize;
                                                                                    let el = te.range.end.line as usize;
                                                                                    let ec = te.range.end.character as usize;
                                                                                    if sl < lines.len() {
                                                                                        let mut result_lines: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
                                                                                        if sl == el {
                                                                                            let line_str = &result_lines[sl];
                                                                                            let sc = sc.min(line_str.len());
                                                                                            let ec = ec.min(line_str.len());
                                                                                            let mut l = result_lines[sl].clone();
                                                                                            l.replace_range(sc..ec, &te.new_text);
                                                                                            result_lines[sl] = l;
                                                                                        }
                                                                                        new_content = result_lines.join("\n");
                                                                                    }
                                                                                }
                                                                                edits.push((fpath, new_content));
                                                                            }
                                                                        }
                                                                    }
                                                                    edits
                                                                });
                                                                CodeAction {
                                                                    title: ca.title,
                                                                    kind: ca.kind.map(|k| k.as_str().to_string()).unwrap_or_default(),
                                                                    edit}
                                                            }
                                                            lsp_types::CodeActionOrCommand::Command(cmd) => CodeAction {
                                                                title: cmd.title,
                                                                kind: "command".to_string(),
                                                                edit: None}})
                                                        .collect();
                                                    // Merge with local fallback actions
                                                    let mut all = actions;
                                                    all.extend(generate_code_actions(&path2, line, col));
                                                    let _ = actions_tx2.send(all);
                                                    return;
                                                }
                                            }
                                        }
                                    }
                                    // Fallback: local code actions only
                                    let actions = generate_code_actions(&path2, line, col);
                                    let _ = actions_tx2.send(actions);
                                });
                            }
                            Some(LspCommand::RequestDocumentSymbols { path }) => {
                                let syms_tx2  = syms_tx.clone();
                                let path2     = path.clone();
                                let client_opt = manager.client_for_file(&path).cloned();
                                tokio::spawn(async move {
                                    if let Some(client) = client_opt {
                                        match client.document_symbols(&path2).await {
                                            Ok(syms) if !syms.is_empty() => {
                                                let entries = flatten_symbols(&syms, 0);
                                                let _ = syms_tx2.send(entries);
                                                return;
                                            }
                                            _ => {}
                                        }
                                    }
                                    // Fallback: regex-based symbol scan
                                    let entries = parse_symbols_from_file(&path2);
                                    let _ = syms_tx2.send(entries);
                                });
                            }
                            Some(LspCommand::SaveFile { path }) => {
                                manager.did_save(&path);
                            }
                            Some(LspCommand::RequestPeekDefinition { path, line, col }) => {
                                // The server counts columns in UTF-16 units; `col` is a byte offset.
                                let col16 = lsp_column(&manager, pending_change.as_ref(), &path, line, col);
                                if let Some(client) = manager.client_for_file(&path).cloned() {
                                    let path2  = path.clone();
                                    let evt_tx = event_tx.clone();
                                    let peek_tx2 = peek_tx.clone();
                                    tokio::spawn(async move {
                                        match client.goto_definition(&path2, line, col16).await {
                                            Ok(locs) => {
                                                if let Some(loc) = locs.into_iter().next() {
                                                    let target_path = uri_path(&loc.uri);
                                                    let target_line = loc.range.start.line as usize; // 0-based
                                                    // Read 15 lines centered on the target
                                                    let lines_snapshot: Vec<String> =
                                                        std::fs::read_to_string(&target_path)
                                                            .map(|content| {
                                                                let all: Vec<&str> = content.lines().collect();
                                                                let total = all.len();
                                                                let start = target_line.saturating_sub(7);
                                                                let end = (target_line + 8).min(total);
                                                                all[start..end]
                                                                    .iter()
                                                                    .enumerate()
                                                                    .map(|(i, l)| {
                                                                        let ln = start + i + 1; // 1-based
                                                                        let marker = if start + i == target_line { ">" } else { " " };
                                                                        format!("{marker}{ln:>4}  {l}")
                                                                    })
                                                                    .collect()
                                                            })
                                                            .unwrap_or_default();
                                                    if !lines_snapshot.is_empty() {
                                                        let _ = peek_tx2.try_send(lines_snapshot);
                                                    }
                                                    // Also fire a Definition event so goto_definition signal updates
                                                    let _ = evt_tx.send(LspEvent::Definition(vec![loc]));
                                                }
                                            }
                                            Err(e) => tracing::debug!(target: "phazeai_ui::lsp", "peek definition error: {e}")}
                                    });
                                }
                            }
                            Some(LspCommand::RequestCodeLens { path }) => {
                                let code_lens_tx2 = code_lens_tx.clone();
                                let path2 = path.clone();
                                let client_opt = manager.client_for_file(&path).cloned();
                                tokio::spawn(async move {
                                    let entries = {
                                        // LspClient doesn't yet expose textDocument/codeLens,
                                        // so we use the file-scan fallback in all cases.
                                        // client_opt is available for future extension.
                                        let _client_opt = client_opt;
                                        code_lens_from_file(&path2)
                                    };
                                    let _ = code_lens_tx2.try_send((path2, entries));
                                });
                            }
                            Some(LspCommand::RequestWorkspaceSymbols { query }) => {
                                // Try each active LSP client for workspace symbols.
                                // Fall back to a ripgrep-based symbol scan if no LSP client handles it.
                                let ws_syms_tx2 = ws_syms_tx.clone();
                                let query2      = query.clone();
                                let ws_root2    = ws_root_for_refs.clone();
                                // Collect any available client (prefer rust-analyzer or ts-server).
                                let client_opt: Option<std::sync::Arc<phazeai_core::LspClient>> =
                                    manager.client_for_language("rust")
                                    .or_else(|| manager.client_for_language("typescript"))
                                    .or_else(|| manager.client_for_language("python"))
                                    .cloned();
                                tokio::spawn(async move {
                                    if let Some(client) = client_opt {
                                        match client.workspace_symbol(&query2).await {
                                            Ok(syms) if !syms.is_empty() => {
                                                let entries = syms.into_iter().map(|si| {
                                                    let kind_str = symbol_kind_str(si.kind);
                                                    SymbolEntry {
                                                        name: si.name,
                                                        kind: kind_str,
                                                        line: si.location.range.start.line + 1,
                                                        depth: 0,
                                                        path: phazeai_core::lsp::text::uri_to_path(&si.location.uri)}
                                                }).collect::<Vec<_>>();
                                                let _ = ws_syms_tx2.try_send(entries);
                                                return;
                                            }
                                            _ => {}
                                        }
                                    }
                                    // Fallback: ripgrep-based workspace symbol scan
                                    let entries = ripgrep_workspace_symbols(&query2, &ws_root2);
                                    let _ = ws_syms_tx2.try_send(entries);
                                });
                            }
                            Some(LspCommand::RequestImplementation { path, line, col }) => {
                                // The server counts columns in UTF-16 units; `col` is a byte offset.
                                let col16 = lsp_column(&manager, pending_change.as_ref(), &path, line, col);
                                if let Some(client) = manager.client_for_file(&path).cloned() {
                                    let path2  = path.clone();
                                    let evt_tx = event_tx.clone();
                                    tokio::spawn(async move {
                                        match client.goto_implementation(&path2, line, col16).await {
                                            Ok(locs) => {
                                                let _ = evt_tx.send(LspEvent::Definition(locs));
                                            }
                                            Err(e) => tracing::debug!(target: "phazeai_ui::lsp", "implementation error: {e}")}
                                    });
                                }
                            }
                            Some(LspCommand::RequestFoldingRanges { path }) => {
                                let fold_tx2 = fold_ranges_tx.clone();
                                let path2 = path.clone();
                                let client_opt = manager.client_for_file(&path).cloned();
                                tokio::spawn(async move {
                                    if let Some(client) = client_opt {
                                        match client.folding_range(&path2).await {
                                            Ok(ranges) => {
                                                let pairs: Vec<(u32, u32)> = ranges
                                                    .into_iter()
                                                    .filter(|r| r.start_line != r.end_line)
                                                    .map(|r| (r.start_line, r.end_line))
                                                    .collect();
                                                let _ = fold_tx2.try_send(pairs);
                                            }
                                            Err(e) => tracing::debug!(target: "phazeai_ui::lsp", "folding_range error: {e}")}
                                    }
                                });
                            }
                            Some(LspCommand::OrganizeImports { path }) => {
                                if let Some(client) = manager.client_for_file(&path).cloned() {
                                    let path2 = path.clone();
                                    tokio::spawn(async move {
                                        // Build a codeAction request with only source.organizeImports
                                        let uri = match phazeai_core::lsp::text::path_to_uri(&path2) {
                                            Ok(u) => u,
                                            Err(_) => return};
                                        let params = lsp_types::CodeActionParams {
                                            text_document: lsp_types::TextDocumentIdentifier {
                                                uri: uri.clone()},
                                            range: lsp_types::Range {
                                                start: lsp_types::Position { line: 0, character: 0 },
                                                end:   lsp_types::Position { line: 0, character: 0 }},
                                            context: lsp_types::CodeActionContext {
                                                diagnostics: vec![],
                                                only: Some(vec![
                                                    lsp_types::CodeActionKind::SOURCE_ORGANIZE_IMPORTS,
                                                ]),
                                                trigger_kind: None},
                                            work_done_progress_params: Default::default(),
                                            partial_result_params: Default::default()};
                                        match client.code_action(params).await {
                                            Ok(actions) => {
                                                for action in actions {
                                                    if let lsp_types::CodeActionOrCommand::CodeAction(ca) = action {
                                                        if let Some(edit) = ca.edit {
                                                            apply_workspace_edit(edit, "", "");
                                                        }
                                                    }
                                                }
                                            }
                                            Err(e) => tracing::debug!(target: "phazeai_ui::lsp", "organize imports error: {e}")}
                                    });
                                } else {
                                    // No language server: sort the Rust `use` block
                                    // locally. The file watcher shows the result.
                                    if let Err(e) = organize_rust_imports_on_disk(&path) {
                                        tracing::warn!(target: "phazeai_ui::lsp", "organize imports of {} not applied: {e}", path.display());
                                    }
                                }
                            }
                            Some(LspCommand::RequestInlayHints { path, start_line, end_line }) => {
                                // The end of the range, clamped to the end of the
                                // document the server has: a line or column past
                                // it fails the whole request ("Invalid offset").
                                let end = document_end(&manager, pending_change.as_ref(), &path, end_line);
                                let inlay_tx2 = inlay_tx.clone();
                                let path2 = path.clone();
                                let client_opt = manager.client_for_file(&path).cloned();
                                tokio::spawn(async move {
                                    // Only the language server's own hints: a
                                    // guess (every integer `: i32`) would be
                                    // wrong as often as not.
                                    let mut entries = Vec::new();
                                    if let Some(client) = client_opt {
                                        if let Ok(hints) = client.inlay_hints(&path2, start_line, end).await {
                                            entries = hints.into_iter().map(|h| {
                                                let label = match &h.label {
                                                    lsp_types::InlayHintLabel::String(s) => s.clone(),
                                                    lsp_types::InlayHintLabel::LabelParts(parts) => {
                                                        parts.iter().map(|p| p.value.as_str()).collect::<String>()
                                                    }
                                                };
                                                InlayHintEntry {
                                                    line: h.position.line,
                                                    col: h.position.character,
                                                    label}
                                            }).collect();
                                        }
                                    }
                                    // Sent even when empty, so old hints go.
                                    let _ = inlay_tx2.try_send((path2, entries));
                                });
                            }
                            Some(LspCommand::Shutdown) | None => break}
                    }

                    // ── Watchdog: restart any dead language servers ──────────
                    _ = watchdog.tick() => {
                        manager.health_check().await;
                    }

                    // ── Debounce flush: forward buffered ChangeFile ──────────
                    _ = tokio::time::sleep_until(change_deadline), if pending_change.is_some() => {
                        if let Some((path, text, version)) = pending_change.take() {
                            manager.did_change(&path, version, &text);
                        }
                        change_deadline = far_future; // reset timer to idle
                    }

                    // ── LSP server event ─────────────────────────────────────
                    event = event_rx.recv() => {
                        match event {
                            Some(LspEvent::Diagnostics { uri, diagnostics }) => {
                                let uri_str = uri.to_string();
                                let path = uri_path(&uri);

                                if diagnostics.is_empty() {
                                    all_diags.remove(&uri_str);
                                } else {
                                    let entries = diagnostics.iter().map(|d| DiagEntry {
                                        path: path.clone(),
                                        line: d.range.start.line + 1,
                                        col:  d.range.start.character + 1,
                                        message:  d.message.clone(),
                                        severity: severity_from_lsp(d.severity)}).collect();
                                    all_diags.insert(uri_str, entries);
                                }

                                let flat: Vec<DiagEntry> =
                                    all_diags.values().flatten().cloned().collect();
                                let _ = diag_tx.try_send(flat);
                            }

                            Some(LspEvent::Completions(items)) => {
                                let entries: Vec<CompletionEntry> = items.iter().map(|item| {
                                    // Prefer TextEdit text, then insert_text, then label.
                                    let insert_text = item.insert_text.clone()
                                        .or_else(|| item.text_edit.as_ref().map(|te| {
                                            use lsp_types::CompletionTextEdit;
                                            match te {
                                                CompletionTextEdit::Edit(e) =>
                                                    e.new_text.clone(),
                                                CompletionTextEdit::InsertAndReplace(e) =>
                                                    e.new_text.clone()}
                                        }))
                                        .unwrap_or_else(|| item.label.clone());

                                    CompletionEntry {
                                        label:       item.label.clone(),
                                        insert_text,
                                        detail:      item.detail.clone()}
                                }).collect();
                                let _ = comp_tx.try_send(entries);
                            }

                            Some(LspEvent::Definition(locs)) => {
                                if let Some(loc) = locs.into_iter().next() {
                                    let path = uri_path(&loc.uri);
                                    let result = DefinitionResult {
                                        path,
                                        line: loc.range.start.line + 1,
                                        col:  loc.range.start.character + 1};
                                    let _ = def_tx.try_send(result);
                                }
                            }
                            Some(LspEvent::Hover(Some(hover))) => {
                                let text = hover_to_string(hover);
                                if !text.is_empty() {
                                    let _ = hover_tx.try_send(text);
                                }
                            }
                            Some(LspEvent::References(locs)) => {
                                let entries: Vec<ReferenceEntry> = locs.into_iter().map(|loc| {
                                    let path = uri_path(&loc.uri);
                                    ReferenceEntry {
                                        path,
                                        line: loc.range.start.line + 1,
                                        col:  loc.range.start.character + 1}
                                }).collect();
                                let _ = refs_tx.try_send(entries);
                            }
                            Some(LspEvent::Log(msg)) => {
                                if msg == "__progress_end__" {
                                    let _ = progress_tx.try_send(None);
                                } else if let Some(text) = msg.strip_prefix("__progress__") {
                                    let label = if text.len() > 40 {
                                        let end = text.floor_char_boundary(40);
                                        format!("{}…", &text[..end])
                                    } else {
                                        text.to_string()
                                    };
                                    let _ = progress_tx.try_send(Some(label));
                                }
                                // __progress_create__ and other Log messages are silently ignored.
                            }
                            Some(_) => {} // other events ignored
                            None => break, // event channel closed
                        }
                    }
                }
            }
        });
    });

    // Wire all std::sync channels into Floem's reactive system.
    let diag_chan = create_signal_from_channel(diag_rx);
    let comp_chan = create_signal_from_channel(comp_rx);
    let def_chan = create_signal_from_channel(def_rx);
    let hover_chan = create_signal_from_channel(hover_rx);
    let refs_chan = create_signal_from_channel(refs_rx);
    let actions_chan = create_signal_from_channel(actions_rx);
    let sig_chan = create_signal_from_channel(sig_rx);
    let syms_chan = create_signal_from_channel(syms_rx);
    let ws_syms_chan = create_signal_from_channel(ws_syms_rx);
    let progress_chan = create_signal_from_channel(progress_rx);
    let peek_chan = create_signal_from_channel(peek_rx);
    let code_lens_chan = create_signal_from_channel(code_lens_rx);
    let fold_ranges_chan = create_signal_from_channel(fold_ranges_rx);
    let inlay_chan = create_signal_from_channel(inlay_rx);

    let diag_sig: RwSignal<Vec<DiagEntry>> = create_rw_signal(vec![]);
    let comp_sig: RwSignal<Vec<CompletionEntry>> = create_rw_signal(vec![]);
    let def_sig: RwSignal<Option<DefinitionResult>> = create_rw_signal(None);
    let hover_sig: RwSignal<Option<String>> = create_rw_signal(None);
    let refs_sig: RwSignal<Vec<ReferenceEntry>> = create_rw_signal(vec![]);
    let actions_sig: RwSignal<Vec<CodeAction>> = create_rw_signal(vec![]);
    let sig_help_sig: RwSignal<Option<SignatureHelpResult>> = create_rw_signal(None);
    let syms_sig: RwSignal<Vec<SymbolEntry>> = create_rw_signal(vec![]);
    let ws_syms_sig: RwSignal<Vec<SymbolEntry>> = create_rw_signal(vec![]);
    let lsp_progress_sig: RwSignal<Option<String>> = create_rw_signal(None);
    let peek_def_lines_sig: RwSignal<Vec<String>> = create_rw_signal(vec![]);
    let code_lens_sig: RwSignal<PerFile<CodeLensEntry>> = create_rw_signal(HashMap::new());
    let folding_ranges_sig: RwSignal<Vec<(u32, u32)>> = create_rw_signal(vec![]);
    let inlay_hints_sig: RwSignal<PerFile<InlayHintEntry>> = create_rw_signal(HashMap::new());

    create_effect(move |_| {
        if let Some(entries) = diag_chan.get() {
            diag_sig.set(entries);
        }
    });
    create_effect(move |_| {
        if let Some(entries) = comp_chan.get() {
            comp_sig.set(entries);
        }
    });
    create_effect(move |_| {
        if let Some(result) = def_chan.get() {
            def_sig.set(Some(result));
        }
    });
    create_effect(move |_| {
        if let Some(text) = hover_chan.get() {
            hover_sig.set(Some(text));
        }
    });
    create_effect(move |_| {
        if let Some(entries) = refs_chan.get() {
            refs_sig.set(entries);
        }
    });
    create_effect(move |_| {
        if let Some(actions) = actions_chan.get() {
            actions_sig.set(actions);
        }
    });
    create_effect(move |_| {
        if let Some(result) = sig_chan.get() {
            sig_help_sig.set(Some(result));
        }
    });
    create_effect(move |_| {
        if let Some(entries) = syms_chan.get() {
            syms_sig.set(entries);
        }
    });
    create_effect(move |_| {
        if let Some(entries) = ws_syms_chan.get() {
            ws_syms_sig.set(entries);
        }
    });
    create_effect(move |_| {
        if let Some(val) = progress_chan.get() {
            lsp_progress_sig.set(val);
        }
    });
    create_effect(move |_| {
        if let Some(lines) = peek_chan.get() {
            peek_def_lines_sig.set(lines);
        }
    });
    create_effect(move |_| {
        if let Some((path, entries)) = code_lens_chan.get() {
            code_lens_sig.update(|m| remember(m, path, entries));
        }
    });
    create_effect(move |_| {
        if let Some(pairs) = fold_ranges_chan.get() {
            folding_ranges_sig.set(pairs);
        }
    });
    create_effect(move |_| {
        if let Some((path, hints)) = inlay_chan.get() {
            inlay_hints_sig.update(|m| remember(m, path, hints));
        }
    });

    LspBridgeSignals {
        cmd_tx: lsp_cmd_tx,
        diagnostics: diag_sig,
        completions: comp_sig,
        goto_definition: def_sig,
        hover_text: hover_sig,
        references: refs_sig,
        code_actions: actions_sig,
        sig_help: sig_help_sig,
        doc_symbols: syms_sig,
        workspace_symbols: ws_syms_sig,
        lsp_progress: lsp_progress_sig,
        peek_def_lines: peek_def_lines_sig,
        code_lens: code_lens_sig,
        folding_ranges: folding_ranges_sig,
        inlay_hints: inlay_hints_sig,
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Extract plain text from an `lsp_types::Hover` value.
pub fn hover_to_string(hover: lsp_types::Hover) -> String {
    use lsp_types::HoverContents;
    match hover.contents {
        HoverContents::Scalar(ms) => marked_string_to_text(ms),
        HoverContents::Array(items) => items
            .into_iter()
            .map(marked_string_to_text)
            .collect::<Vec<_>>()
            .join("\n\n"),
        HoverContents::Markup(markup) => markup.value,
    }
}

fn marked_string_to_text(ms: lsp_types::MarkedString) -> String {
    match ms {
        lsp_types::MarkedString::String(s) => s,
        lsp_types::MarkedString::LanguageString(ls) => ls.value,
    }
}

pub fn severity_from_lsp(s: Option<lsp_types::DiagnosticSeverity>) -> DiagSeverity {
    if s == Some(lsp_types::DiagnosticSeverity::WARNING) {
        DiagSeverity::Warning
    } else if s == Some(lsp_types::DiagnosticSeverity::INFORMATION) {
        DiagSeverity::Info
    } else if s == Some(lsp_types::DiagnosticSeverity::HINT) {
        DiagSeverity::Hint
    } else {
        DiagSeverity::Error
    }
}

// ── Fallback helpers ──────────────────────────────────────────────────────────

/// Extract the word at the given 0-based (line, col) from file content.
fn word_at_position(path: &std::path::Path, line: u32, col: u32) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let target_line = text.lines().nth(line as usize)?;
    let col = (col as usize).min(target_line.len());
    // Walk backward to start of word
    let start = target_line[..col]
        .char_indices()
        .rev()
        .take_while(|(_, c)| c.is_alphanumeric() || *c == '_')
        .last()
        .map(|(i, _)| i)
        .unwrap_or(col);
    // Walk forward to end of word
    let end = target_line[col..]
        .char_indices()
        .take_while(|(_, c)| c.is_alphanumeric() || *c == '_')
        .last()
        .map(|(i, _)| col + i + 1)
        .unwrap_or(col);
    let word = target_line[start..end].to_string();
    if word.is_empty() {
        None
    } else {
        Some(word)
    }
}

/// Ripgrep-based fallback for find-references.
/// Runs `rg --json <word> <workspace>` and parses the output into ReferenceEntry.
fn ripgrep_references(
    path: &std::path::Path,
    line: u32,
    col: u32,
    workspace: &std::path::Path,
) -> Vec<ReferenceEntry> {
    let word = match word_at_position(path, line, col) {
        Some(w) if !w.is_empty() => w,
        _ => return vec![],
    };

    let output = phazeai_core::process::std_command("rg")
        .args(["--json", "-w", &word, workspace.to_string_lossy().as_ref()])
        .output();

    let output = match output {
        Ok(o) => o,
        Err(_) => return vec![],
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut entries = Vec::new();

    for line_str in stdout.lines() {
        // Parse each JSON line; skip anything that isn't a "match" event.
        let val: serde_json::Value = match serde_json::from_str(line_str) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if val.get("type").and_then(|t| t.as_str()) != Some("match") {
            continue;
        }

        // Use a closure to allow `?`-style early returns without polluting the outer fn.
        let parsed: Option<Vec<ReferenceEntry>> = (|| {
            let data = val.get("data")?;
            let file_path = data.get("path")?.get("text")?.as_str()?;
            let line_num = data.get("line_number")?.as_u64()? as u32;
            let submatches = data.get("submatches")?.as_array()?;
            let mut local = Vec::new();
            for sm in submatches {
                let col_start = sm.get("start")?.as_u64()? as u32 + 1;
                local.push(ReferenceEntry {
                    path: PathBuf::from(file_path),
                    line: line_num,
                    col: col_start,
                });
            }
            Some(local)
        })();

        if let Some(mut new_entries) = parsed {
            entries.append(&mut new_entries);
        }
    }

    entries
}

fn generate_code_actions(path: &PathBuf, line: u32, col: u32) -> Vec<CodeAction> {
    let mut actions = Vec::new();

    // Always offer "Format Document"
    actions.push(CodeAction {
        title: "Format Document".to_string(),
        kind: "source.formatDocument".to_string(),
        edit: None, // handled procedurally by the UI
    });

    // If file is Rust, offer "Organize Imports" (sort/dedup `use` lines)
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if ext == "rs" {
        actions.push(CodeAction {
            title: "Organize Imports (sort use declarations)".to_string(),
            kind: "source.organizeImports".to_string(),
            edit: organize_rust_imports(path),
        });
    }

    // Context-specific: if word under cursor looks like a variable, offer "Rename Symbol"
    if let Some(word) = word_at_position(path, line, col) {
        if !word.is_empty() {
            actions.push(CodeAction {
                title: format!("Find All References to '{word}'"),
                kind: "refactor.findReferences".to_string(),
                edit: None,
            });
        }
    }

    actions
}

/// Sort and deduplicate top-level `use` declarations in a Rust file.
/// Returns `Some(vec![(path, new_content)])` if the file changed, else `None`.
fn organize_rust_imports(path: &PathBuf) -> Option<Vec<(PathBuf, String)>> {
    let content = std::fs::read_to_string(path).ok()?;
    let new_content = organize_rust_imports_text(&content)?;
    Some(vec![(path.clone(), new_content)])
}

/// Organize imports in a Rust file when no language server can: sort the
/// first run of `use` declarations and write the file back, but only if it
/// still holds the text that was sorted (a formatter may have run since).
fn organize_rust_imports_on_disk(path: &std::path::Path) -> Result<bool, String> {
    if path.extension().and_then(|e| e.to_str()) != Some("rs") {
        return Ok(false);
    }
    let content = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let Some(new_content) = organize_rust_imports_text(&content) else {
        return Ok(false);
    };
    let now = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    if now != content {
        return Ok(false);
    }
    std::fs::write(path, new_content).map_err(|e| e.to_string())?;
    Ok(true)
}

/// Does this (trimmed) line start a `use` declaration, with or without a
/// visibility (`pub`, `pub(crate)`, `pub(super)`, `pub(in path)`)?
fn starts_use_decl(trimmed: &str) -> bool {
    use_decl_path(trimmed).is_some()
}

/// The text after `use` when this (trimmed) line starts a `use` declaration.
fn use_decl_path(trimmed: &str) -> Option<&str> {
    let mut rest = trimmed;
    if let Some(after) = rest.strip_prefix("pub") {
        let after_vis = if let Some(inner) = after.strip_prefix('(') {
            &inner[inner.find(')')? + 1..]
        } else {
            after
        };
        if !after_vis.starts_with(char::is_whitespace) {
            return None;
        }
        rest = after_vis.trim_start();
    }
    let path = rest.strip_prefix("use")?;
    path.starts_with(char::is_whitespace)
        .then(|| path.trim_start())
}

/// Sort and deduplicate the first block of top-level `use` declarations in
/// Rust source text. Returns the new text, or `None` when nothing changes.
///
/// - A declaration may span several lines (`use a::{\n b,\n c,\n};`); it is
///   moved as a whole.
/// - Single-line attributes (`#[cfg(test)]`) and doc comments directly above a
///   declaration stay attached to it.
/// - Blank lines split the block into groups that are sorted on their own,
///   the way rustfmt keeps groups apart; the blank lines stay where they are.
/// - The block ends at the first line that is not part of a declaration (a
///   comment, an item, a macro), so nothing else in the file moves.
/// - Line endings (`\n` or `\r\n`) and the final newline are kept.
fn organize_rust_imports_text(content: &str) -> Option<String> {
    let newline = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let lines: Vec<&str> = content.lines().collect();

    // Where the block starts: the first `use` line, or the run of attribute
    // lines directly above it.
    let first_use = lines.iter().position(|l| {
        // Only top-level declarations: no indentation.
        !l.starts_with(char::is_whitespace) && starts_use_decl(l.trim())
    })?;
    let mut start = first_use;
    while start > 0 && is_attr_line(lines[start - 1]) {
        start -= 1;
    }

    // Parse the block into groups of statements; each statement is its lines.
    // `layout` keeps the blank lines between groups exactly as they were.
    enum Part {
        Group(Vec<Vec<String>>),
        Blank,
    }
    let mut layout: Vec<Part> = Vec::new();
    let mut group: Vec<Vec<String>> = Vec::new();
    let mut pending: Vec<String> = Vec::new();
    let mut i = start;
    let mut end = start; // one past the last line of the block
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !pending.is_empty() {
                break; // attributes followed by a blank line: not ours
            }
            // A blank line only belongs to the block if a declaration follows;
            // decided when the next statement is taken.
            let mut j = i;
            while j < lines.len() && lines[j].trim().is_empty() {
                j += 1;
            }
            let mut k = j;
            while k < lines.len() && is_attr_line(lines[k]) {
                k += 1;
            }
            let next_is_use = k < lines.len()
                && !lines[k].starts_with(char::is_whitespace)
                && starts_use_decl(lines[k].trim());
            if !next_is_use {
                break;
            }
            if !group.is_empty() {
                layout.push(Part::Group(std::mem::take(&mut group)));
            }
            for _ in i..j {
                layout.push(Part::Blank);
            }
            i = j;
            continue;
        }
        if is_attr_line(line) {
            pending.push(line.to_string());
            i += 1;
            continue;
        }
        if line.starts_with(char::is_whitespace) || !starts_use_decl(trimmed) {
            break;
        }
        // A declaration: read until its `;` at brace depth 0.
        let mut stmt = std::mem::take(&mut pending);
        let mut depth: i32 = 0;
        let mut closed = false;
        while i < lines.len() {
            let l = lines[i];
            stmt.push(l.to_string());
            i += 1;
            let code = l.split("//").next().unwrap_or("");
            for ch in code.chars() {
                match ch {
                    '{' => depth += 1,
                    '}' => depth -= 1,
                    _ => {}
                }
            }
            if depth <= 0 && code.trim_end().ends_with(';') {
                closed = true;
                break;
            }
        }
        if !closed {
            return None; // unfinished declaration: leave the file alone
        }
        group.push(stmt);
        end = i;
    }
    if !group.is_empty() {
        layout.push(Part::Group(group));
    }

    // Sort each group by the path it imports (attributes and visibility
    // aside, so `pub use b` sorts after `use a`), then drop exact duplicates.
    let key = |stmt: &Vec<String>| -> (String, String) {
        let text = stmt
            .iter()
            .filter(|l| !is_attr_line(l))
            .map(|l| l.trim())
            .collect::<Vec<_>>()
            .join(" ");
        let path = use_decl_path(&text).unwrap_or(&text).to_string();
        (path, text)
    };
    let mut out_block: Vec<String> = Vec::new();
    for part in layout {
        match part {
            Part::Blank => out_block.push(String::new()),
            Part::Group(mut stmts) => {
                stmts.sort_by_key(|s| key(s));
                stmts.dedup();
                for s in stmts {
                    out_block.extend(s);
                }
            }
        }
    }

    let old_block: Vec<String> = lines[start..end].iter().map(|s| s.to_string()).collect();
    if out_block == old_block {
        return None;
    }
    let mut out: Vec<String> = lines[..start].iter().map(|s| s.to_string()).collect();
    out.extend(out_block);
    out.extend(lines[end..].iter().map(|s| s.to_string()));
    let mut text = out.join(newline);
    if content.ends_with('\n') {
        text.push_str(newline);
    }
    Some(text)
}

/// A whole-line outer attribute (`#[cfg(test)]`) or doc comment (`///`),
/// which belongs to the declaration below it.
fn is_attr_line(line: &str) -> bool {
    let t = line.trim();
    !line.starts_with(char::is_whitespace)
        && ((t.starts_with("#[") && t.ends_with(']'))
            || (t.starts_with("///") && !t.starts_with("////")))
}

/// Replace all whole-word occurrences of `old` with `new_name` in `text`.
/// Uses a simple byte-scan so we don't need a regex dependency.
fn replace_whole_word(text: &str, old: &str, new_name: &str) -> String {
    if old.is_empty() {
        return text.to_string();
    }
    let mut result = String::with_capacity(text.len());
    let mut remaining = text;
    while let Some(pos) = remaining.find(old) {
        let before = &remaining[..pos];
        let after_start = pos + old.len();
        // Check word boundaries: char before and after must not be word chars.
        let before_ok = before
            .chars()
            .last()
            .map(|c| !c.is_alphanumeric() && c != '_')
            .unwrap_or(true);
        let after_ok = remaining[after_start..]
            .chars()
            .next()
            .map(|c| !c.is_alphanumeric() && c != '_')
            .unwrap_or(true);
        if before_ok && after_ok {
            result.push_str(before);
            result.push_str(new_name);
        } else {
            result.push_str(before);
            result.push_str(old);
        }
        remaining = &remaining[after_start..];
    }
    result.push_str(remaining);
    result
}

/// The LSP column (UTF-16 units) of byte column `col` on `line` of `path`,
/// from the text the server has (or is about to get) for it; the disk copy
/// when the file is not open. `col` unchanged when the line is unknown.
fn lsp_column(
    manager: &LspManager,
    pending: Option<&(PathBuf, String, i32)>,
    path: &std::path::Path,
    line: u32,
    col: u32,
) -> u32 {
    use phazeai_core::lsp::text::{line_text, utf16_col};
    let disk;
    let text = match pending
        .filter(|(p, _, _)| p == path)
        .map(|(_, text, _)| text.as_str())
        .or_else(|| manager.document_text(path))
    {
        Some(text) => text,
        None => {
            disk = std::fs::read_to_string(path).unwrap_or_default();
            disk.as_str()
        }
    };
    line_text(text, line)
        .map(|l| utf16_col(l, col as usize))
        .unwrap_or(col)
}

/// The end of line `line` of `path` as an LSP position, or the end of the
/// document when it has fewer lines; from the same text as [`lsp_column`].
fn document_end(
    manager: &LspManager,
    pending: Option<&(PathBuf, String, i32)>,
    path: &std::path::Path,
    line: u32,
) -> (u32, u32) {
    let disk;
    let text = match pending
        .filter(|(p, _, _)| p == path)
        .map(|(_, text, _)| text.as_str())
        .or_else(|| manager.document_text(path))
    {
        Some(text) => text,
        None => {
            disk = std::fs::read_to_string(path).unwrap_or_default();
            disk.as_str()
        }
    };
    phazeai_core::lsp::text::end_of_line_or_text(text, line)
}

/// The local path a URI from the language server names (the URI's text when
/// it is not a `file://` URI).
pub fn uri_path(uri: &lsp_types::Uri) -> PathBuf {
    phazeai_core::lsp::text::uri_to_path(uri).unwrap_or_else(|| PathBuf::from(uri.as_str()))
}

/// Apply an LSP `WorkspaceEdit` by rewriting files on disk. A file whose edits
/// cannot be applied (unreadable, or a position the file does not have) is
/// left as it was, and so is everything else in that file.
fn apply_workspace_edit(edit: lsp_types::WorkspaceEdit, old_word: &str, new_name: &str) {
    let mut files: Vec<(lsp_types::Uri, Vec<lsp_types::TextEdit>)> = Vec::new();
    let flatten =
        |edits: Vec<lsp_types::OneOf<lsp_types::TextEdit, lsp_types::AnnotatedTextEdit>>| {
            edits
                .into_iter()
                .map(|e| match e {
                    lsp_types::OneOf::Left(t) => t,
                    lsp_types::OneOf::Right(a) => a.text_edit,
                })
                .collect::<Vec<_>>()
        };
    // Prefer document_changes (newer LSP); fall back to the changes map.
    if let Some(doc_changes) = edit.document_changes {
        use lsp_types::{DocumentChangeOperation, DocumentChanges};
        match doc_changes {
            DocumentChanges::Edits(edits) => {
                for te in edits {
                    files.push((te.text_document.uri, flatten(te.edits)));
                }
            }
            DocumentChanges::Operations(ops) => {
                for op in ops {
                    if let DocumentChangeOperation::Edit(te) = op {
                        files.push((te.text_document.uri, flatten(te.edits)));
                    }
                }
            }
        }
    } else if let Some(changes) = edit.changes {
        files.extend(changes);
    }
    if files.is_empty() {
        tracing::debug!(target: "phazeai_ui::lsp", "apply_workspace_edit: no edits (old={old_word} new={new_name})");
    }
    for (uri, edits) in files {
        let path = uri_path(&uri);
        if let Err(e) = apply_text_edits(&path, &edits) {
            tracing::warn!(target: "phazeai_ui::lsp", "edit of {} not applied: {e}", path.display());
        }
    }
}

/// Apply LSP `edits` to the file at `path`. The positions are the protocol's
/// (lines and UTF-16 units); line breaks and the final newline are kept.
fn apply_text_edits(path: &std::path::Path, edits: &[lsp_types::TextEdit]) -> Result<(), String> {
    let content = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let new_content = phazeai_core::lsp::text::apply_text_edits(&content, edits)?;
    if new_content != content {
        std::fs::write(path, new_content).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Parse an lsp_types::SignatureHelp into our simplified struct.
pub fn parse_signature_help(sh: lsp_types::SignatureHelp) -> Option<SignatureHelpResult> {
    // An active signature the server numbers past the list means the first
    // one (the protocol's rule for an out-of-range value).
    let active_sig = sh.active_signature.unwrap_or(0) as usize;
    let active_sig = if active_sig < sh.signatures.len() {
        active_sig
    } else {
        0
    };
    let sig = sh.signatures.into_iter().nth(active_sig)?;
    let label = sig.label.clone();
    let active_param = sh.active_parameter.or(sig.active_parameter).unwrap_or(0) as usize;
    let params: Vec<String> = sig
        .parameters
        .unwrap_or_default()
        .into_iter()
        .map(|p| match p.label {
            lsp_types::ParameterLabel::Simple(s) => s,
            // Offsets count UTF-16 units of the label, not bytes.
            lsp_types::ParameterLabel::LabelOffsets([s, e]) => {
                let start = phazeai_core::lsp::text::byte_col(&label, s);
                let end = phazeai_core::lsp::text::byte_col(&label, e);
                label.get(start..end).unwrap_or("").to_string()
            }
        })
        .collect();
    Some(SignatureHelpResult {
        label,
        active_param,
        params,
    })
}

/// Flatten nested `lsp_types::DocumentSymbol` tree into a flat list with depth info.
pub fn flatten_symbols(syms: &[lsp_types::DocumentSymbol], depth: u32) -> Vec<SymbolEntry> {
    let mut out = Vec::new();
    for sym in syms {
        let kind = match sym.kind {
            lsp_types::SymbolKind::FUNCTION => "fn",
            lsp_types::SymbolKind::METHOD => "fn",
            lsp_types::SymbolKind::STRUCT => "struct",
            lsp_types::SymbolKind::ENUM => "enum",
            lsp_types::SymbolKind::INTERFACE => "trait",
            lsp_types::SymbolKind::VARIABLE => "let",
            lsp_types::SymbolKind::CONSTANT => "const",
            lsp_types::SymbolKind::TYPE_PARAMETER => "type",
            lsp_types::SymbolKind::MODULE => "mod",
            lsp_types::SymbolKind::NAMESPACE => "mod",
            _ => "item",
        };
        out.push(SymbolEntry {
            name: sym.name.clone(),
            kind: kind.to_string(),
            line: sym.selection_range.start.line + 1,
            depth,
            path: None,
        });
        if let Some(children) = &sym.children {
            out.extend(flatten_symbols(children, depth + 1));
        }
    }
    out
}

/// Fallback: scan a source file for symbol definitions with a simple pattern match.
pub fn parse_symbols_from_file(path: &PathBuf) -> Vec<SymbolEntry> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let mut symbols = Vec::new();

    for (i, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        let indent = line.len() - trimmed.len();
        let depth = (indent / 4) as u32;

        let entry = if ext == "rs" {
            if let Some(rest) = trimmed
                .strip_prefix("pub async fn ")
                .or_else(|| trimmed.strip_prefix("async fn "))
                .or_else(|| trimmed.strip_prefix("pub fn "))
                .or_else(|| trimmed.strip_prefix("fn "))
            {
                let name = rest.split(['(', '<', ' ']).next().unwrap_or("").to_string();
                Some(("fn", name))
            } else if let Some(rest) = trimmed
                .strip_prefix("pub struct ")
                .or_else(|| trimmed.strip_prefix("struct "))
            {
                let name = rest.split([' ', '<', '{']).next().unwrap_or("").to_string();
                Some(("struct", name))
            } else if let Some(rest) = trimmed
                .strip_prefix("pub enum ")
                .or_else(|| trimmed.strip_prefix("enum "))
            {
                let name = rest.split([' ', '<', '{']).next().unwrap_or("").to_string();
                Some(("enum", name))
            } else if let Some(rest) = trimmed
                .strip_prefix("pub trait ")
                .or_else(|| trimmed.strip_prefix("trait "))
            {
                let name = rest.split([' ', '<', '{']).next().unwrap_or("").to_string();
                Some(("trait", name))
            } else if let Some(rest) = trimmed.strip_prefix("impl ") {
                let name = rest.split([' ', '<', '{']).next().unwrap_or("").to_string();
                Some(("impl", name))
            } else if let Some(rest) = trimmed
                .strip_prefix("pub mod ")
                .or_else(|| trimmed.strip_prefix("mod "))
            {
                let name = rest.split([' ', '{']).next().unwrap_or("").to_string();
                Some(("mod", name))
            } else {
                None
            }
        } else if matches!(ext, "js" | "ts" | "jsx" | "tsx") {
            if let Some(rest) = trimmed.strip_prefix("function ") {
                let name = rest.split(['(', ' ']).next().unwrap_or("").to_string();
                Some(("fn", name))
            } else if let Some(rest) = trimmed.strip_prefix("class ") {
                let name = rest.split([' ', '{']).next().unwrap_or("").to_string();
                Some(("class", name))
            } else {
                None
            }
        } else if ext == "py" {
            if let Some(rest) = trimmed.strip_prefix("def ") {
                let name = rest.split(['(', ':']).next().unwrap_or("").to_string();
                Some(("fn", name))
            } else if let Some(rest) = trimmed.strip_prefix("class ") {
                let name = rest.split(['(', ':']).next().unwrap_or("").to_string();
                Some(("class", name))
            } else {
                None
            }
        } else {
            None
        };

        if let Some((kind, name)) = entry {
            if !name.is_empty() {
                symbols.push(SymbolEntry {
                    name,
                    kind: kind.to_string(),
                    line: (i as u32) + 1,
                    depth,
                    path: None,
                });
            }
        }
    }
    symbols
}

/// Convert an LSP `SymbolKind` to a short human-readable string.
pub fn symbol_kind_str(kind: lsp_types::SymbolKind) -> String {
    use lsp_types::SymbolKind;
    match kind {
        SymbolKind::FILE => "file",
        SymbolKind::MODULE => "mod",
        SymbolKind::NAMESPACE => "ns",
        SymbolKind::PACKAGE => "pkg",
        SymbolKind::CLASS => "class",
        SymbolKind::METHOD => "method",
        SymbolKind::PROPERTY => "prop",
        SymbolKind::FIELD => "field",
        SymbolKind::CONSTRUCTOR => "ctor",
        SymbolKind::ENUM => "enum",
        SymbolKind::INTERFACE => "trait",
        SymbolKind::FUNCTION => "fn",
        SymbolKind::VARIABLE => "var",
        SymbolKind::CONSTANT => "const",
        SymbolKind::STRING => "str",
        SymbolKind::NUMBER => "num",
        SymbolKind::BOOLEAN => "bool",
        SymbolKind::ARRAY => "array",
        SymbolKind::OBJECT => "obj",
        SymbolKind::KEY => "key",
        SymbolKind::NULL => "null",
        SymbolKind::ENUM_MEMBER => "variant",
        SymbolKind::STRUCT => "struct",
        SymbolKind::EVENT => "event",
        SymbolKind::OPERATOR => "op",
        SymbolKind::TYPE_PARAMETER => "type",
        _ => "sym",
    }
    .to_string()
}

/// Words that may come before a declaration's keyword and are not its kind.
const DECL_PREFIXES: &[&str] = &[
    "pub",
    "pub(crate)",
    "pub(super)",
    "async",
    "unsafe",
    "const",
    "extern",
    "export",
    "default",
    "static",
    "abstract",
    "public",
    "private",
    "protected",
    "final",
];

/// Declaration keywords the fallback symbol search looks for.
const DECL_KEYWORDS: &[&str] = &[
    "fn",
    "struct",
    "impl",
    "trait",
    "enum",
    "class",
    "def",
    "function",
    "interface",
    "type",
];

/// The kind and name of the declaration on a source line (`pub async fn
/// load(` gives `("fn", "load")`), skipping visibility and modifier words.
/// `None` when the line does not start with a declaration.
pub fn declaration_kind_and_name(line: &str) -> Option<(String, String)> {
    let mut words = line.split_whitespace().peekable();
    while let Some(w) = words.peek() {
        if DECL_PREFIXES.contains(w) || w.starts_with("pub(") {
            words.next();
        } else {
            break;
        }
    }
    let kind = words.next()?;
    if !DECL_KEYWORDS.contains(&kind) {
        return None;
    }
    let name: String = words
        .next()?
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    (!name.is_empty()).then(|| (kind.to_string(), name))
}

/// Ripgrep-based fallback workspace symbol search.
/// Scans for function/struct/trait/impl/class/def declarations matching `query`.
fn ripgrep_workspace_symbols(query: &str, workspace: &std::path::Path) -> Vec<SymbolEntry> {
    if query.is_empty() {
        return vec![];
    }

    // Lines that look like declarations whose name contains the query. The
    // query is matched literally: characters like `(` or `.` are not regex.
    let pattern = format!(
        r"(?i)\b({})\s+\w*{}",
        DECL_KEYWORDS.join("|"),
        regex::escape(query)
    );

    let output = phazeai_core::process::std_command("rg")
        .args([
            "--json",
            "--max-count=100",
            "--type-add=code:*.{rs,py,js,ts,go,rb,java,cs,cpp,c,kt}",
            "--type=code",
            "-e",
            &pattern,
            workspace.to_string_lossy().as_ref(),
        ])
        .output();

    let output = match output {
        Ok(o) => o,
        Err(_) => return vec![],
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut entries = Vec::new();

    for line_str in stdout.lines() {
        let val: serde_json::Value = match serde_json::from_str(line_str) {
            Ok(v) => v,
            Err(_) => continue,
        };
        if val.get("type").and_then(|t| t.as_str()) != Some("match") {
            continue;
        }

        let parsed: Option<SymbolEntry> = (|| {
            let data = val.get("data")?;
            let file_path = data.get("path")?.get("text")?.as_str()?;
            let line_num = data.get("line_number")?.as_u64()? as u32;
            let text = data.get("lines")?.get("text")?.as_str()?.trim();
            let (kind, name) = declaration_kind_and_name(text)?;
            Some(SymbolEntry {
                name,
                kind,
                line: line_num,
                depth: 0,
                path: Some(PathBuf::from(file_path)),
            })
        })();

        if let Some(entry) = parsed {
            entries.push(entry);
        }
    }

    entries
}

/// Fallback code lens generation from a source file.
/// Scans for function/method definitions and attaches a "Run" or "Test" label.
pub fn code_lens_from_file(path: &PathBuf) -> Vec<CodeLensEntry> {
    let content = match std::fs::read_to_string(path) {
        Ok(c) => c,
        Err(_) => return vec![],
    };
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    let mut lenses = Vec::new();

    for (i, line) in content.lines().enumerate() {
        let trimmed = line.trim();
        let line_num = (i as u32) + 1; // 1-based

        let label = if ext == "rs" {
            if trimmed.starts_with("#[test]") || trimmed.starts_with("#[tokio::test]") {
                Some("Run Test".to_string())
            } else if trimmed.starts_with("pub fn ")
                || trimmed.starts_with("fn ")
                || trimmed.starts_with("pub async fn ")
                || trimmed.starts_with("async fn ")
            {
                let rest = trimmed
                    .trim_start_matches("pub async fn ")
                    .trim_start_matches("async fn ")
                    .trim_start_matches("pub fn ")
                    .trim_start_matches("fn ");
                let name = rest.split(['(', '<', ' ']).next().unwrap_or("").to_string();
                if !name.is_empty() {
                    Some(format!("fn {name}"))
                } else {
                    None
                }
            } else {
                None
            }
        } else if matches!(ext, "js" | "ts" | "jsx" | "tsx") {
            if trimmed.starts_with("function ") || trimmed.starts_with("export function ") {
                Some("Run".to_string())
            } else {
                None
            }
        } else if ext == "py" {
            if trimmed.starts_with("def test_") {
                Some("Run Test".to_string())
            } else if trimmed.starts_with("def ") {
                Some("Run".to_string())
            } else {
                None
            }
        } else {
            None
        };

        if let Some(lbl) = label {
            lenses.push(CodeLensEntry {
                line: line_num,
                label: lbl,
            });
        }
    }

    lenses
}

#[cfg(test)]
mod per_file_tests {
    use super::*;
    use std::path::Path;

    fn hint(line: u32, label: &str) -> InlayHintEntry {
        InlayHintEntry {
            line,
            col: 4,
            label: label.into(),
        }
    }

    #[test]
    fn each_file_keeps_its_own_hints() {
        let mut map: PerFile<InlayHintEntry> = HashMap::new();
        remember(&mut map, PathBuf::from("/p/a.rs"), vec![hint(1, ": i32")]);
        remember(
            &mut map,
            PathBuf::from("/p/b.rs"),
            vec![hint(7, ": String")],
        );
        // A split pane on b.rs and the main pane on a.rs see their own.
        let a = for_file(&map, Some(Path::new("/p/a.rs")));
        let b = for_file(&map, Some(Path::new("/p/b.rs")));
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].label, ": i32");
        assert_eq!(b[0].label, ": String");
        // A fresh answer replaces the file's old hints; empty clears them.
        remember(&mut map, PathBuf::from("/p/a.rs"), vec![]);
        assert!(for_file(&map, Some(Path::new("/p/a.rs"))).is_empty());
        assert_eq!(for_file(&map, Some(Path::new("/p/b.rs"))).len(), 1);
        // No file open, or nothing arrived yet: nothing shown.
        assert!(for_file(&map, None).is_empty());
        assert!(for_file(&map, Some(Path::new("/p/c.rs"))).is_empty());
    }

    #[test]
    fn the_number_of_files_kept_is_bounded() {
        let mut map: PerFile<CodeLensEntry> = HashMap::new();
        for i in 0..(PER_FILE_CAP + 20) {
            remember(&mut map, PathBuf::from(format!("/p/{i}.rs")), vec![]);
        }
        assert_eq!(map.len(), PER_FILE_CAP);
        let last = PathBuf::from(format!("/p/{}.rs", PER_FILE_CAP + 19));
        assert!(map.contains_key(&last), "the newest file is always kept");
        // Updating a file already kept never drops another.
        let kept: Vec<PathBuf> = map.keys().cloned().collect();
        remember(&mut map, kept[0].clone(), vec![]);
        assert_eq!(map.len(), PER_FILE_CAP);
    }
}

#[cfg(test)]
mod organize_imports_tests {
    use super::{
        organize_rust_imports_on_disk, organize_rust_imports_text, starts_use_decl, use_decl_path,
    };

    #[test]
    fn sorts_and_dedups_single_line_uses_keeping_the_final_newline() {
        let src = "use std::io;\nuse std::fs;\nuse std::io;\n\nfn main() {}\n";
        let out = organize_rust_imports_text(src).unwrap();
        assert_eq!(out, "use std::fs;\nuse std::io;\n\nfn main() {}\n");
    }

    #[test]
    fn already_sorted_is_left_alone() {
        assert_eq!(
            organize_rust_imports_text("use a::b;\nuse c::d;\n\nfn f() {}\n"),
            None
        );
        assert_eq!(organize_rust_imports_text("fn f() {}\n"), None);
    }

    #[test]
    fn multi_line_declarations_move_as_a_whole() {
        let src = "use std::{\n    fs,\n    io,\n};\nuse anyhow::Result;\n\nfn f() {}\n";
        let out = organize_rust_imports_text(src).unwrap();
        assert_eq!(
            out,
            "use anyhow::Result;\nuse std::{\n    fs,\n    io,\n};\n\nfn f() {}\n"
        );
    }

    #[test]
    fn attributes_and_docs_stay_with_their_declaration() {
        let src = "use zeta::Z;\n#[cfg(test)]\nuse alpha::A;\n/// Re-exported.\npub use beta::B;\n\nfn f() {}\n";
        let out = organize_rust_imports_text(src).unwrap();
        assert_eq!(
            out,
            "#[cfg(test)]\nuse alpha::A;\n/// Re-exported.\npub use beta::B;\nuse zeta::Z;\n\nfn f() {}\n"
        );
    }

    #[test]
    fn blank_line_groups_are_sorted_separately() {
        let src = "use std::io;\nuse std::fs;\n\nuse crate::b;\nuse crate::a;\n\nfn f() {}\n";
        let out = organize_rust_imports_text(src).unwrap();
        assert_eq!(
            out,
            "use std::fs;\nuse std::io;\n\nuse crate::a;\nuse crate::b;\n\nfn f() {}\n"
        );
    }

    #[test]
    fn stops_at_the_first_line_that_is_not_a_declaration() {
        // The comment ends the block; the `use` lines after it are not moved
        // above it, and the struct's derive stays on the struct.
        let src =
            "use b::B;\nuse a::A;\n// helpers\nuse d::D;\nuse c::C;\n#[derive(Debug)]\nstruct S;\n";
        let out = organize_rust_imports_text(src).unwrap();
        assert_eq!(
            out,
            "use a::A;\nuse b::B;\n// helpers\nuse d::D;\nuse c::C;\n#[derive(Debug)]\nstruct S;\n"
        );
    }

    #[test]
    fn indented_uses_and_inner_attributes_are_not_touched() {
        let src = "#![allow(dead_code)]\nfn f() {\n    use b::B;\n    use a::A;\n}\n";
        assert_eq!(organize_rust_imports_text(src), None);
    }

    #[test]
    fn keeps_crlf_line_endings() {
        let src = "use b::B;\r\nuse a::A;\r\n\r\nfn f() {}\r\n";
        let out = organize_rust_imports_text(src).unwrap();
        assert_eq!(out, "use a::A;\r\nuse b::B;\r\n\r\nfn f() {}\r\n");
    }

    #[test]
    fn unfinished_declaration_leaves_the_file_alone() {
        assert_eq!(
            organize_rust_imports_text("use b::B;\nuse a::{\n    x,\n"),
            None
        );
    }

    #[test]
    fn recognises_visibility_forms() {
        assert!(starts_use_decl("use a::b;"));
        assert!(starts_use_decl("pub use a::b;"));
        assert!(starts_use_decl("pub(crate) use a::b;"));
        assert!(starts_use_decl("pub(in crate::x) use a::b;"));
        assert!(!starts_use_decl("user_id();"));
        assert!(!starts_use_decl("pub fn f() {}"));
        assert!(!starts_use_decl("public use"));
        assert_eq!(
            use_decl_path("pub(in crate::user) use x::Y;"),
            Some("x::Y;")
        );
    }

    #[test]
    fn on_disk_writes_rust_files_only() {
        let dir = std::env::temp_dir().join(format!("phaze-organize-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rs = dir.join("lib.rs");
        std::fs::write(&rs, "use b::B;\nuse a::A;\n").unwrap();
        assert_eq!(organize_rust_imports_on_disk(&rs), Ok(true));
        assert_eq!(
            std::fs::read_to_string(&rs).unwrap(),
            "use a::A;\nuse b::B;\n"
        );
        // Second run: nothing to do.
        assert_eq!(organize_rust_imports_on_disk(&rs), Ok(false));
        let txt = dir.join("notes.txt");
        std::fs::write(&txt, "use b::B;\nuse a::A;\n").unwrap();
        assert_eq!(organize_rust_imports_on_disk(&txt), Ok(false));
        assert_eq!(
            std::fs::read_to_string(&txt).unwrap(),
            "use b::B;\nuse a::A;\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
