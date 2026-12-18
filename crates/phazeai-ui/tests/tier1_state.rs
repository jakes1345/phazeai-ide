//! Tier 1: the IDE's own state logic, without a window or GPU.
//!
//! Every test calls the production function the app uses: the command
//! palette's filter and command list, the global shortcuts and the commands
//! they name, the activity bar's click rule, theme names, the git panel's
//! status parser and the completion popup's filter. Nothing is re-implemented
//! here. Session save/load is tested in `app.rs` (`session_state_tests`) and
//! a tab's modified flag in `panels/editor.rs` (`tab_tests`).
//!
//! Run: `cargo test -p phazeai-ui --test tier1_state`

use floem::keyboard::{Key, Modifiers, NamedKey};
use phazeai_ui::app::{
    activity_bar_click, all_commands, palette_matches, Tab, LEFT_PANEL_OPEN_WIDTH,
};
use phazeai_ui::commands::{create_default_commands, match_global_shortcut};
use phazeai_ui::lsp_bridge::{matching_completions, step_completion, CompletionEntry};
use phazeai_ui::panels::git::{parse_porcelain, GitFileStatus};
use phazeai_ui::ThemeVariant;

// ── Command palette ──────────────────────────────────────────────────────────

fn palette_labels(query: &str) -> Vec<&'static str> {
    let commands = all_commands();
    palette_matches(&commands, query)
        .into_iter()
        .map(|i| commands[i].label)
        .collect()
}

#[test]
fn palette_empty_query_lists_every_command_in_order() {
    let commands = all_commands();
    let all: Vec<_> = commands.iter().map(|c| c.label).collect();
    assert_eq!(palette_labels(""), all);
    assert!(all.len() > 20, "the palette offers {} commands", all.len());
}

#[test]
fn palette_labels_are_unique() {
    let mut labels: Vec<_> = all_commands().iter().map(|c| c.label).collect();
    let n = labels.len();
    labels.sort();
    labels.dedup();
    assert_eq!(labels.len(), n, "two palette commands share a label");
}

#[test]
fn palette_offers_every_theme() {
    let themes = palette_labels("theme:");
    for v in ThemeVariant::all() {
        let label = format!("Theme: {}", v.name());
        assert!(
            themes.iter().any(|t| *t == label),
            "{label} missing from {themes:?}"
        );
    }
}

#[test]
fn palette_matching_ignores_case() {
    assert_eq!(palette_labels("TOGGLE"), palette_labels("toggle"));
    assert!(!palette_labels("toggle").is_empty());
}

#[test]
fn palette_matches_inside_labels_not_only_at_the_start() {
    let hits = palette_labels("file");
    assert!(hits.contains(&"Open File…"), "{hits:?}");
    assert!(hits.iter().all(|l| l.to_lowercase().contains("file")));
}

#[test]
fn palette_no_match_is_empty() {
    assert!(palette_labels("zzzz-no-such-command").is_empty());
}

// ── Global shortcuts ─────────────────────────────────────────────────────────

fn shortcut(ch: &str, mods: Modifiers) -> Option<String> {
    match_global_shortcut(&Key::Character(ch.into()), &mods)
}

#[test]
fn layout_shortcuts_name_their_commands() {
    let c = Modifiers::CONTROL;
    assert_eq!(
        shortcut("j", c).as_deref(),
        Some("workbench.action.toggleBottomPanel")
    );
    assert_eq!(
        shortcut("b", c).as_deref(),
        Some("workbench.action.toggleSidebar")
    );
    assert_eq!(
        shortcut("\\", c).as_deref(),
        Some("workbench.action.toggleRightPanel")
    );
    assert_eq!(
        shortcut("p", c).as_deref(),
        Some("workbench.action.quickOpen")
    );
    assert_eq!(
        shortcut("p", c | Modifiers::SHIFT).as_deref(),
        Some("workbench.action.showCommands")
    );
}

#[test]
fn shortcut_letters_match_in_either_case() {
    let c = Modifiers::CONTROL | Modifiers::SHIFT;
    assert_eq!(shortcut("P", c), shortcut("p", c));
}

#[test]
fn plain_keys_and_named_keys_are_not_global_shortcuts() {
    assert_eq!(shortcut("j", Modifiers::empty()), None);
    assert_eq!(
        match_global_shortcut(&Key::Named(NamedKey::Enter), &Modifiers::CONTROL),
        None
    );
}

#[test]
fn every_global_shortcut_names_a_registered_command() {
    // A shortcut whose command id has no command does nothing when pressed.
    let registry = create_default_commands();
    let ids: Vec<&str> = registry.get_all().iter().map(|c| c.id).collect();
    let mods = [
        Modifiers::CONTROL,
        Modifiers::CONTROL | Modifiers::SHIFT,
        Modifiers::CONTROL | Modifiers::ALT,
    ];
    let mut found = 0;
    for ch in "abcdefghijklmnopqrstuvwxyz0123456789=-,\\".chars() {
        for m in mods {
            if let Some(id) = shortcut(&ch.to_string(), m) {
                found += 1;
                assert!(
                    ids.contains(&id.as_str()),
                    "{ch} with {m:?} names {id}, which no command has"
                );
            }
        }
    }
    assert!(found >= 15, "only {found} shortcuts found");
}

// ── Activity bar ─────────────────────────────────────────────────────────────

#[test]
fn clicking_the_open_tab_closes_the_panel() {
    let next = activity_bar_click(Tab::Explorer, true, Tab::Explorer);
    assert!(!next.open);
    assert_eq!(next.width, 0.0);
    assert_eq!(next.tab, Tab::Explorer);
}

#[test]
fn clicking_another_tab_switches_and_keeps_the_panel_open() {
    let next = activity_bar_click(Tab::Explorer, true, Tab::Git);
    assert_eq!(next.tab, Tab::Git);
    assert!(next.open);
    assert_eq!(next.width, LEFT_PANEL_OPEN_WIDTH);
}

#[test]
fn clicking_any_tab_while_closed_opens_it() {
    for clicked in [Tab::Explorer, Tab::Search, Tab::Git] {
        let next = activity_bar_click(Tab::Explorer, false, clicked);
        assert_eq!(next.tab, clicked);
        assert!(next.open);
        assert_eq!(next.width, LEFT_PANEL_OPEN_WIDTH);
    }
}

#[test]
fn a_run_of_clicks() {
    let mut state = (Tab::Explorer, true);
    let mut click = |tab| {
        let n = activity_bar_click(state.0, state.1, tab);
        state = (n.tab, n.open);
        state
    };
    assert_eq!(click(Tab::Search), (Tab::Search, true));
    assert_eq!(click(Tab::Search), (Tab::Search, false));
    assert_eq!(click(Tab::Git), (Tab::Git, true));
    assert_eq!(click(Tab::Explorer), (Tab::Explorer, true));
}

// ── Theme names ──────────────────────────────────────────────────────────────

#[test]
fn theme_display_names_map_back_to_their_theme() {
    for v in ThemeVariant::all() {
        assert_eq!(ThemeVariant::from_name(v.name()), *v, "{}", v.name());
    }
}

#[test]
fn theme_names_ignore_case_spaces_and_dashes() {
    assert_eq!(ThemeVariant::from_name("DRACULA"), ThemeVariant::Dracula);
    assert_eq!(
        ThemeVariant::from_name("tokyo-night"),
        ThemeVariant::TokyoNight
    );
    assert_eq!(ThemeVariant::from_name("Nord_Dark"), ThemeVariant::NordDark);
}

#[test]
fn theme_short_names() {
    assert_eq!(ThemeVariant::from_name("cyber"), ThemeVariant::Cyberpunk);
    assert_eq!(ThemeVariant::from_name("matrix"), ThemeVariant::MatrixGreen);
    assert_eq!(
        ThemeVariant::from_name("synthwave"),
        ThemeVariant::Synthwave84
    );
    assert_eq!(ThemeVariant::from_name("default"), ThemeVariant::Phaze);
}

#[test]
fn unknown_theme_falls_back_to_dark() {
    assert_eq!(ThemeVariant::from_name("no-such-theme"), ThemeVariant::Dark);
    assert_eq!(ThemeVariant::from_name(""), ThemeVariant::Dark);
}

// ── Git panel status ─────────────────────────────────────────────────────────

fn paths(entries: &[phazeai_ui::panels::git::GitFileEntry]) -> Vec<(&str, GitFileStatus)> {
    entries
        .iter()
        .map(|e| (e.path.as_str(), e.status.clone()))
        .collect()
}

#[test]
fn git_status_sorts_files_into_staged_unstaged_and_untracked() {
    let out = " M src/main.rs\0A  src/new.rs\0?? notes.txt\0D  old.rs\0";
    let s = parse_porcelain(out);
    assert_eq!(
        paths(&s.staged),
        vec![
            ("src/new.rs", GitFileStatus::Added),
            ("old.rs", GitFileStatus::Deleted)
        ]
    );
    assert_eq!(
        paths(&s.unstaged),
        vec![("src/main.rs", GitFileStatus::Modified)]
    );
    assert_eq!(
        paths(&s.untracked),
        vec![("notes.txt", GitFileStatus::Untracked)]
    );
    assert!(s.staged.iter().all(|e| e.staged));
    assert!(s.unstaged.iter().all(|e| !e.staged));
}

#[test]
fn git_status_lists_a_file_changed_on_both_sides_twice() {
    let s = parse_porcelain("MM lib.rs\0");
    assert_eq!(paths(&s.staged), vec![("lib.rs", GitFileStatus::Modified)]);
    assert_eq!(
        paths(&s.unstaged),
        vec![("lib.rs", GitFileStatus::Modified)]
    );
}

#[test]
fn git_status_keeps_spaces_in_paths() {
    let s = parse_porcelain("?? my notes/todo list.md\0");
    assert_eq!(s.untracked[0].path, "my notes/todo list.md");
}

#[test]
fn git_status_rename_gives_the_new_path_and_skips_the_old() {
    // `-z` puts the old path in its own record after the new one.
    let s = parse_porcelain("R  src/new_name.rs\0src/old_name.rs\0 M other.rs\0");
    assert_eq!(
        paths(&s.staged),
        vec![("src/new_name.rs", GitFileStatus::Renamed)]
    );
    assert_eq!(
        paths(&s.unstaged),
        vec![("other.rs", GitFileStatus::Modified)]
    );
}

#[test]
fn git_status_shows_merge_conflicts() {
    let s = parse_porcelain("UU both.rs\0AA added.rs\0DU gone.rs\0");
    assert_eq!(
        paths(&s.unstaged),
        vec![
            ("both.rs", GitFileStatus::Conflicted),
            ("added.rs", GitFileStatus::Conflicted),
            ("gone.rs", GitFileStatus::Conflicted),
        ]
    );
    assert!(s.staged.is_empty());
}

#[test]
fn git_status_empty_output_is_clean() {
    let s = parse_porcelain("");
    assert!(s.staged.is_empty() && s.unstaged.is_empty() && s.untracked.is_empty());
}

#[test]
fn git_status_from_a_real_repository() {
    let dir = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let ok = std::process::Command::new("git")
            .args(args)
            .current_dir(dir.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        assert!(ok, "git {args:?} failed");
    };
    git(&["init", "-q"]);
    git(&["config", "user.email", "t@example.com"]);
    git(&["config", "user.name", "T"]);
    std::fs::write(dir.path().join("a b.txt"), "one\n").unwrap();
    std::fs::write(dir.path().join("keep.txt"), "x\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "first"]);
    git(&["mv", "a b.txt", "renamed file.txt"]);
    std::fs::write(dir.path().join("keep.txt"), "y\n").unwrap();
    std::fs::write(dir.path().join("new.txt"), "n\n").unwrap();

    let out = std::process::Command::new("git")
        .args(["status", "--porcelain", "-z"])
        .current_dir(dir.path())
        .output()
        .unwrap();
    let s = parse_porcelain(&String::from_utf8_lossy(&out.stdout));
    assert_eq!(
        paths(&s.staged),
        vec![("renamed file.txt", GitFileStatus::Renamed)]
    );
    assert_eq!(
        paths(&s.unstaged),
        vec![("keep.txt", GitFileStatus::Modified)]
    );
    assert_eq!(
        paths(&s.untracked),
        vec![("new.txt", GitFileStatus::Untracked)]
    );
}

// ── Completion popup ─────────────────────────────────────────────────────────

fn completions(labels: &[&str]) -> Vec<CompletionEntry> {
    labels
        .iter()
        .map(|l| CompletionEntry {
            label: l.to_string(),
            insert_text: l.to_string(),
            detail: None,
        })
        .collect()
}

#[test]
fn completion_empty_filter_shows_everything() {
    let items = completions(&["println", "print", "eprintln"]);
    assert_eq!(matching_completions(&items, ""), vec![0, 1, 2]);
}

#[test]
fn completion_filter_matches_anywhere_in_the_label_in_any_case() {
    let items = completions(&["println", "Print", "eprintln", "format"]);
    // "print" is inside "eprintln" too: the popup matches anywhere.
    assert_eq!(matching_completions(&items, "PRINT"), vec![0, 1, 2]);
    assert_eq!(matching_completions(&items, "form"), vec![3]);
}

#[test]
fn completion_filter_with_no_match_is_empty() {
    let items = completions(&["println"]);
    assert!(matching_completions(&items, "xyz").is_empty());
}

#[test]
fn completion_arrows_move_among_the_shown_entries_only() {
    let items = completions(&["println", "format", "print", "eprint"]);
    // "print" shows 0, 2 and 3; 1 is hidden.
    assert_eq!(step_completion(&items, "print", 0, true), Some(2));
    assert_eq!(step_completion(&items, "print", 2, true), Some(3));
    assert_eq!(
        step_completion(&items, "print", 3, true),
        Some(3),
        "stops at the end"
    );
    assert_eq!(step_completion(&items, "print", 3, false), Some(2));
    assert_eq!(
        step_completion(&items, "print", 0, false),
        Some(0),
        "stops at the top"
    );
}

#[test]
fn completion_arrows_from_a_hidden_entry_go_to_the_first_shown() {
    let items = completions(&["println", "format", "print"]);
    assert_eq!(step_completion(&items, "print", 1, true), Some(0));
    assert_eq!(step_completion(&items, "zzz", 0, true), None);
}
