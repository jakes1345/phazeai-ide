# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

> **Start here.** Read [`docs/MISSION.md`](docs/MISSION.md) (what PhazeAI is, its principles, and the rules for automated runs) and [`docs/STATUS.md`](docs/STATUS.md) (what is real today, known problems, how to build and test on Linux) before changing anything. Where they disagree with the code, the code is right: fix the doc.

## Commands

```bash
# Build
cargo build --workspace            # debug build — all crates
cargo build --release --workspace  # release build
cargo build -p phazeai-ui          # Floem GUI only (primary IDE)
cargo build -p phazeai-cli         # ratatui TUI only

# Run
cargo run -p phazeai-ui            # launch Floem desktop IDE  ← PRIMARY
cargo run -p phazeai-cli           # launch ratatui terminal UI

# Test
cargo test --workspace             # all tests
cargo test -p phazeai-core         # core engine tests
cargo test -p phazeai-ui           # UI state + snapshot tests

# Lint & Format
cargo clippy --workspace -- -D warnings
cargo fmt --all
```

## Workspace Structure

Cargo workspace:

- **`phazeai-ui`** — PRIMARY desktop IDE, GPU-accelerated via Floem (Vello/wgpu renderer)
- **`phazeai-core`** — shared engine: agent loop, LLM clients, tools, LSP, DAP, config, privacy policy, code search, built-in local AI
- **`phazeai-cli`** — terminal UI (`ratatui`)
- **`phazeai-plugin-api`** / **`phazeai-plugin-canary`** — native plugin ABI + test plugin
- **`ollama-rs`** — local fork with custom streaming/chat-history features

> **NOTE**: `phazeai-ide` (the old egui/eframe GUI) has been **permanently deleted**.
> All GUI work is in `phazeai-ui` (Floem). Never reference egui or eframe.
> `phazeai-cloud` and the Account panel were removed (no backend exists);
> the multi-agent orchestrator was removed (no callers) — both live in git history.

Config is stored at `~/.config/phazeai/config.toml` (auto-created on first run).
Session (open files, panel sizes) at `~/.config/phazeai/session.toml`.

## Core Architecture

### Agent Loop (`phazeai-core/src/agent/core.rs`)

The central execution model is a streaming agentic loop:

1. Send user message to LLM, receive streaming tokens
2. Parse tool calls from the stream
3. Invoke approval callback (user-facing confirmation or auto-approve)
4. Execute tool, append result to conversation history
5. Repeat until LLM returns a response with no tool calls

`run_with_events()` emits `AgentEvent` variants (`TextDelta`, `ToolCall`, `ToolResult`, `Complete`, `Error`) over a `tokio::sync::mpsc` channel for real-time UI updates.

### LLM Provider System (`phazeai-core/src/llm/`)

- `LlmClient` trait (`traits.rs`) — all providers implement this async streaming interface
- `ProviderRegistry` (`provider.rs`) — registry of `ProviderConfig` structs keyed by `ProviderId`
- All cloud providers except Claude use `OpenAIClient` (OpenAI-compatible API)
- `ModelRouter` (`model_router.rs`) — selects provider/model per task type
- Local model auto-discovery via `discovery.rs`
- `[llm] base_url` moves the active provider (never the built-in one) off its default address: `Settings::build_provider_registry` writes it into that provider's `ProviderConfig`, so every client and the `local_only` check use it. `Settings::check_base_url` (run by `build_llm_client` and the Settings › AI key test) refuses one that is not a full http(s) URL, or that is plain http to another machine for a provider that needs a key. It is the old provider's address, so switch providers with `Settings::set_provider`, which drops it (older builds kept it).

Supported providers: Anthropic Claude, OpenAI, Groq, Together.ai, OpenRouter, Gemini, Ollama (local), LM Studio (local).

### IDE Architecture (`phazeai-ui/src/`)

`IdeState` (in `domain_state/mod.rs`) is a `#[derive(Clone)]` struct of `RwSignal<T>` fields shared across all panels via Floem's reactive system. No `Arc<Mutex<>>` needed — signals are `Copy` and UI-thread-only.

Panels (`panels/`): `editor`, `chat` (with `chat_find`, `chat_markdown`), `composer`, `explorer`, `git`, `blame`, `diff_review`, `terminal`, `search`, `settings` (with `search_settings`, `local_ai`, `privacy`), `design`, `agents`, `btw`, `extensions`, `run_debug`, `remote`, `containers`, `github_actions`, `makefile`.

Key files:
- `domain_state/mod.rs` — `IdeState` decomposition (`WorkbenchState`, `EditorState`, `AiState`, `ProjectState`)
- `app.rs` — overlay views (command palette, file picker, completion popup, Ctrl+K inline edit), key handler, `launch_phaze_ide()`
- `panels/editor.rs` — multi-tab code editor with syntect highlighting, LSP, find/replace, reactive font-size
- `panels/terminal.rs` — terminal panel (tabs, split, zoom, find, AI command bar, command-block list) and the canvas that paints the cell grid; the PTY is `portable-pty`, read on its own thread
- `panels/terminal_emu.rs` — terminal screen model: `alacritty_terminal::Term` driven by its `vte` `Processor` (alacritty's tty/event_loop are not used), replies to queries written back to the PTY, OSC 133/7 shell integration with exact absolute rows (history is trimmed here, not by alacritty), `GridSnapshot` for painting, key/mouse/paste encoding
- `panels/chat.rs` — AI chat with real streaming via `Agent::run_with_events()`
- `panels/git.rs` — git status, stage/commit UI
- `lsp_bridge.rs` — LSP manager, completions, diagnostics signals
- `theme.rs` — 12 themes, `PhazeTheme` / `PhazePalette`; `custom_theme.rs` loads user themes from `~/.config/phazeai/themes/*.toml`; `tokens.rs` holds the spacing/radius/type scales (use them instead of literal sizes)
- `panels/design.rs` + `phazeai-core/src/design.rs` — AI design: prompt → self-contained HTML prototype in `.phazeai/designs/`, guided by `.phazeai/design-system.md`
- `panels/privacy.rs` — Settings › Privacy (policy, local-only toggle, audit log); `panels/local_ai.rs` — Settings › Local AI (hardware, catalog, download, server)

### Floem Reactive Patterns (CRITICAL)

```rust
// Async → UI signal update: use create_ext_action, NOT tokio::spawn signal writes
use floem::reactive::{create_ext_action, Scope};
let scope = Scope::new();
let send = create_ext_action(scope, move |result| { signal.set(result); });
std::thread::spawn(move || { send(do_work()); });

// Channel → signal
let (tx, rx) = std::sync::mpsc::sync_channel(64);
let sig = create_signal_from_channel(rx);  // reads in create_effect

// AI streaming (chat.rs pattern)
std::thread::spawn(move || {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    rt.block_on(async {
        let agent = Agent::new(client);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<AgentEvent>();
        let _ = tokio::join!(agent.run_with_events(&prompt, tx), async {
            while let Some(event) = rx.recv().await { /* handle */ }
        });
    });
});
```

### Floem API Notes (validated)

- `Color::from_rgb8(r,g,b)` / `Color::from_rgba8(r,g,b,a)` — NOT `Color::rgb8()`
- `.with_alpha(f32)` — NOT `.multiply_alpha()`
- `stack()` for fixed tuples, `dyn_stack(items_fn, key_fn, view_fn)` for `Vec`
- `on_event_stop` uses bubble phase (leaf → root); text_editor handles keys before outer containers
- `editor.update_styling(Rc::new(new_style))` — live font-size update without recreating editor
- `SyncSender<T>` is `Clone + Send` — never wrap in `Rc` when passing to threads
- Import `SignalGet` and `SignalUpdate` explicitly from `floem::reactive`
- No `.bottom()` / `.left()` on Style — use `.inset_bottom()` / `.inset_left()`
- `Renderer` trait must be imported for `cx.fill()` in canvas views

### Tool Approval

```rust
pub type ApprovalFn = Box<dyn Fn(String, Value) -> Pin<Box<dyn Future<Output = bool>>> + Send + Sync>;
```

Injected into the agent at construction. `tools/approval.rs` classifies calls
(ReadOnly / Write / Execute / Destructive); a bash command is read-only only
when every `;|&`-separated part is a bare whitelisted program with no
writing/executing flags — extend the allowlists there, with a test, never by
substring matching. CLI `-p` mode uses `--allow read|edit|all` (`oneshot.rs`):
`edit` permits file tools only; any bash call above read-only needs `all`.

The IDE chat waves `write_file` / `edit_file` through its approval callback and
gates them with a diff hook (`Agent::with_diff_hook`) instead. The diff is the
tool's own plan (`Tool::plan_write` → `tools::FileWrite`), and the agent then
commits that same plan, which writes only if the file still holds the diff's
"before"; a call the tool would refuse shows no diff. Any preview of an edit
(the CLI's approval prompt too) uses `tools::apply_edit`: never re-implement
the edit in a preview.

### Privacy (`phazeai-core/src/privacy.rs`)

`.phazeai/privacy.toml` (`deny` globs + `local_only`) plus a built-in secrets
list decide what may reach an AI provider. `privacy::active()` is the
process-wide policy (reloaded on file change); every tool, `@mention`, editor
action, FIM request, design job and git-diff prompt checks it, and every LLM
client is wrapped in `GuardedClient`, which enforces `local_only` per request
and records the audit log (`privacy::audit`, shown in Settings › Privacy). The
policy file itself is protected from mutating tools. New code that sends
project content to a model must go through `PrivacyPolicy::check` and note
attached files in the audit scope.

MCP tool calls are checked in `privacy/mcp.rs` (the bridge in
`tools/mcp_bridge.rs` calls it): every argument that can name a local file is
resolved the way the server would (project root, the server's working
directory and command-line directories, `~`, `file://`, Unicode-equivalent
directory entries) and run through `PrivacyPolicy::check`; a tool the server
doesn't mark `readOnlyHint: true` may not touch `.phazeai/`; and results lose
`git diff` sections, whole-line denied paths, and (for the official filesystem
server) denied listing entries. This is best-effort — it can't see files a
server opens on its own, reaches by another name, or sends over the network.

### Context compaction & budgets (`phazeai-core/src/context/`)

`Agent::run_with_events` calls `compaction::maybe_compact` before each model
call: past 80% of the budget, the oldest turns (never splitting a tool call
from its results, always leaving a user turn first) are folded into a
model-written summary kept in the system prompt. The budget comes from
`Settings::context_budget()` (`llm/context_budget.rs`: model window minus
reply/schema reserve; `[llm] context_tokens` overrides). The IDE chat carries
the summary across sends (`CompactionState` in `panels/chat.rs`).
The same budget sizes the system prompt: instructions (CLAUDE.md and the other
instruction files via `SystemPromptBuilder::with_context_budget`, the IDE
chat's active skill or skill menu) take at most a quarter of it
(`context/system_prompt.rs`, `INSTRUCTIONS_RATIO`), and `fit_instructions`
cuts a file at a line with a marker naming the `read_file` call for the rest.
The CLI builds the prompt per model (the TUI worker rebuilds it on a model
switch); route new file-sourced system-prompt text through `fit_instructions`.

### Code search (`phazeai-core/src/search/`)

In-process keyword search: no external process, no Python, no embedding model.
`CodeSearch` (cheap `Clone`, one per workspace) is created by the UI and the
CLI and shared with the agent's `code_search` / `build_search_index` tools
(`CodeSearchTool`, `BuildIndexTool`); `[search] enabled` turns it off and
`auto_index` makes the IDE build the index when a workspace that looks like a
project (`looks_like_project`: under version control or holding a manifest,
never `/` or a bare home directory) opens instead of on the first search (the
CLI always builds on first use); an old `[sidecar]` table still loads, and
`[search]` wins when both are present. Files are cut into ~40-line
chunks and ranked with BM25 over an inverted index; identifiers are split
(`parseJsonConfig` also indexes `parse`, `json`, `config`) and a file's path
words count toward each of its chunks. One walker (`scan.rs`) decides what is
indexable — `.gitignore`/`.ignore`, no symlinks, build/vendor/hidden dirs,
source extensions, size caps, no binary or non-UTF-8 — so new rules go there,
with a test. `build` is an incremental sync on (mtime, size); editor saves call
`refresh_file`/`remove_file`, which always re-read (call them off the UI
thread). A search also re-walks the root first (throttled to about once a
second; unchanged files are only stat-ed), so files created or edited since are
found by the next search; only a build of the *whole* root marks the index
`built`, a partial `build_search_index {"paths"}` does not. Chunk text is not
kept: hits are re-read from disk, which doubles as a freshness check (a stale
hit is re-indexed and the query re-ranked). A failed read keeps the old entry
(its stamp no longer matches, so it is retried). Removing a file only kills its
chunks; postings of dead chunks are skipped by ranking and dropped by
`Index::compact`. Async calls (`build`, `search`) cancel their blocking work
when the future is dropped, and `reset_root` abandons a walk started for the
old root (`scan::Stop`); `reset_root` is cheap enough for the UI thread (the
old index is freed on its own thread). The
privacy policy is consulted before a file is read at index time and again for
every hit at query time, so a policy change applies at once, and returned files
are noted in the audit scope. Searches wait only for the *first* build; after
that they rank the last committed state, and `status()` reads atomics so the UI
can show "indexing" without blocking.

### Built-in local AI (`phazeai-core/src/local_ai/`)

`ProviderId::BuiltIn` runs llama.cpp's `llama-server` as a child process on a
verified-download GGUF from a curated catalog (`catalog.rs`: exact size +
SHA-256 + license per entry, all Apache-2.0). `hardware.rs` probes RAM/disk,
`download.rs` resumes and verifies, `install.rs` fetches llama.cpp releases
(digest-verified; refuses without one), `server.rs` finds/starts/stops the
server. Config lives in `[local_ai]`; UI in `panels/local_ai.rs`.

### Scheduled runs (`phazeai-core/src/schedule/`)

`.phazeai/schedules.toml` lists `[[task]]`s (`at`/`days` or `every`, `allow`,
`worktree`, `catch_up`, `timeout_minutes`); `Schedule::parse` checks them and
`due` decides from the recorded `TaskState` (`.phazeai/schedule-runs/state.json`)
whether one runs now. `run_task` runs a `phazeai -p … --output-format json`
child (own process group, time limit) and writes a Markdown report; `run_due`
is one check (the IDE's `app/schedules.rs` thread every 30 s, `phazeai schedule
watch`). Nothing runs unless `approval(root)` is `On`: the SHA-256 of the file
the user turned on, kept in the config dir, so a changed file needs a new yes.
Keep schedule runs going through the CLI child so they keep the privacy,
sandbox and permission rules of `-p` mode.

### DAP Debugger (`phazeai-core/src/dap/` + `phazeai-ui/src/debug_session.rs`)

`DapClient` spawns a debug adapter (lldb-dap / lldb-vscode / `gdb -i dap`) and
speaks Content-Length-framed DAP over stdio. `debug_session::run_session` runs
on its own thread, takes `DebugCmd`s from the UI and streams `SessionUpdate`s
back through a sync_channel → `create_signal_from_channel`. Editor: F9 toggles
breakpoints (red gutter dots), stopped line gets a full-width highlight.
F5/F10/F11/⇧F11 = continue/step-over/step-into/step-out.

## Key Dependencies

| Purpose | Crate |
|---------|-------|
| Async runtime | `tokio` (full features) |
| GUI | `floem` (rev `e0dd862`, Lapce fork) |
| TUI | `ratatui 0.29` |
| PTY | `portable-pty` |
| Terminal emulation | `alacritty_terminal` (cell grid + its `vte` processor) |
| Syntax highlighting | `syntect` |
| LSP | `lsp-types 0.97` |
| HTTP | `reqwest 0.12` (json + stream) |
| Serialization | `serde` / `serde_json` |
| Clipboard | `arboard` |
| File dialog | `rfd` |
| Error types | `thiserror` (libs), `anyhow` (binaries) |
