use crate::domain_state::IdeState;
use floem::{
    ext_event::create_ext_action,
    reactive::{create_memo, create_rw_signal, RwSignal, Scope, SignalGet, SignalUpdate},
    views::{
        container, dyn_stack, label, scroll, stack, text_input, v_stack_from_iter, Decorators,
    },
    IntoView,
};
use phazeai_core::CodeSearch;
use std::rc::Rc;

use crate::code_search::{display_path, snippet_preview};
use crate::domain_state::SearchResult;
use crate::theme::PhazeTheme;
use crate::tokens::{font, radius, space, stroke};
use crate::util::{safe_get, safe_get_memo};

/// Tallest the code search hits grow before they scroll, so a page of snippets
/// cannot push the exact-match results out of the panel.
const CODE_RESULTS_MAX_HEIGHT: f64 = 260.0;

/// The search panel — workspace search + multi-file replace.
pub fn search_panel(state: IdeState) -> impl IntoView {
    let theme = state.workbench.theme;
    let query = state.workbench.search_query;
    let results = state.workbench.search_results;
    let code_enabled = state.project.code_search_enabled;
    let code_status = state.project.code_search_status;
    let code_building = state.project.code_search_building;
    let code_results = state.project.code_search_results;
    let code_notice = state.project.code_search_notice;
    let is_searching = create_rw_signal(false);
    let replace_text = create_rw_signal(String::new());
    let replace_open = create_rw_signal(false);
    let replace_status = create_rw_signal(String::new());
    let use_regex = create_rw_signal(false);
    let case_sensitive = create_rw_signal(false);
    let whole_word = create_rw_signal(false);
    let open_editors_only = create_rw_signal(false);
    let include_glob = create_rw_signal(String::new());
    let exclude_glob = create_rw_signal(String::new());

    // Tree view toggle and keyboard selection state
    let tree_view: RwSignal<bool> = create_rw_signal(false);
    let selected_idx: RwSignal<Option<usize>> = create_rw_signal(None);

    // Search history — Up/Down cycles through past queries (capped at 50)
    let search_history: RwSignal<Vec<String>> = create_rw_signal(Vec::new());
    let history_idx: RwSignal<Option<usize>> = create_rw_signal(None);

    // ── Header ───────────────────────────────────────────────────────────────
    let header = container(
        stack((
            label(|| "SEARCH").style(move |s| {
                let p = theme.get().palette;
                s.color(p.text_muted)
                    .font_size(11.0)
                    .font_weight(floem::text::Weight::BOLD)
                    .flex_grow(1.0)
            }),
            // Tree view toggle button
            container(label(move || if tree_view.get() { "⊟" } else { "⊞" }))
                .style(move |s| {
                    let p = theme.get().palette;
                    s.font_size(12.0)
                        .padding_horiz(6.0)
                        .padding_vert(2.0)
                        .border_radius(3.0)
                        .cursor(floem::style::CursorStyle::Pointer)
                        .color(if tree_view.get() {
                            p.accent
                        } else {
                            p.text_muted
                        })
                        .hover(|s| s.background(p.bg_elevated))
                })
                .on_click_stop(move |_| {
                    tree_view.update(|v| *v = !*v);
                    selected_idx.set(None);
                }),
            // Toggle replace mode
            container(label(move || {
                if replace_open.get() {
                    "▾ Replace"
                } else {
                    "▸ Replace"
                }
            }))
            .style(move |s| {
                let p = theme.get().palette;
                s.font_size(10.0)
                    .padding_horiz(6.0)
                    .padding_vert(2.0)
                    .border_radius(3.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .color(p.text_muted)
                    .hover(|s| s.background(theme.get().palette.bg_elevated))
            })
            .on_click_stop(move |_| {
                replace_open.update(|v| *v = !*v);
            }),
        ))
        .style(|s| s.flex_row().items_center().width_full().gap(4.0)),
    )
    .style(move |s| {
        let p = theme.get().palette;
        s.padding_horiz(12.0)
            .padding_vert(8.0)
            .border_bottom(1.0)
            .border_color(p.border)
            .width_full()
    });

    // ── Match count label ─────────────────────────────────────────────────────
    let match_count = create_memo(move |_| {
        let r = results.get();
        if r.is_empty() {
            String::new()
        } else {
            let files: std::collections::HashSet<_> = r.iter().map(|x| &x.path).collect();
            format!("{} results in {} files", r.len(), files.len())
        }
    });
    let count_label = label(move || match_count.get()).style(move |s| {
        let p = theme.get().palette;
        s.font_size(10.0)
            .color(p.text_muted)
            .padding_horiz(8.0)
            .padding_vert(2.0)
            .apply_if(match_count.get().is_empty(), |s| {
                s.display(floem::style::Display::None)
            })
    });

    // ── Search options row ────────────────────────────────────────────────────
    let opt_regex = {
        let t = theme;
        container(label(|| ".*"))
            .style(move |s| {
                let p = t.get().palette;
                s.font_size(11.0)
                    .padding_horiz(6.0)
                    .padding_vert(2.0)
                    .border_radius(3.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .color(if use_regex.get() {
                        p.bg_base
                    } else {
                        p.text_muted
                    })
                    .background(if use_regex.get() {
                        p.accent
                    } else {
                        p.bg_elevated
                    })
                    .border(1.0)
                    .border_color(p.border)
            })
            .on_click_stop(move |_| {
                use_regex.update(|v| *v = !*v);
            })
    };

    let opt_case = {
        let t = theme;
        container(label(|| "Aa"))
            .style(move |s| {
                let p = t.get().palette;
                s.font_size(11.0)
                    .padding_horiz(6.0)
                    .padding_vert(2.0)
                    .border_radius(3.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .color(if case_sensitive.get() {
                        p.bg_base
                    } else {
                        p.text_muted
                    })
                    .background(if case_sensitive.get() {
                        p.accent
                    } else {
                        p.bg_elevated
                    })
                    .border(1.0)
                    .border_color(p.border)
            })
            .on_click_stop(move |_| {
                case_sensitive.update(|v| *v = !*v);
            })
    };

    let opt_word = {
        let t = theme;
        container(label(|| "W"))
            .style(move |s| {
                let p = t.get().palette;
                s.font_size(11.0)
                    .padding_horiz(6.0)
                    .padding_vert(2.0)
                    .border_radius(3.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .color(if whole_word.get() {
                        p.bg_base
                    } else {
                        p.text_muted
                    })
                    .background(if whole_word.get() {
                        p.accent
                    } else {
                        p.bg_elevated
                    })
                    .border(1.0)
                    .border_color(p.border)
            })
            .on_click_stop(move |_| {
                whole_word.update(|v| *v = !*v);
            })
    };

    let opt_open_only = {
        let t = theme;
        container(label(|| "⊞"))
            .style(move |s| {
                let p = t.get().palette;
                s.font_size(11.0)
                    .padding_horiz(6.0)
                    .padding_vert(2.0)
                    .border_radius(3.0)
                    .cursor(floem::style::CursorStyle::Pointer)
                    .color(if open_editors_only.get() {
                        p.bg_base
                    } else {
                        p.text_muted
                    })
                    .background(if open_editors_only.get() {
                        p.accent
                    } else {
                        p.bg_elevated
                    })
                    .border(1.0)
                    .border_color(p.border)
            })
            .on_click_stop(move |_| {
                open_editors_only.update(|v| *v = !*v);
            })
    };

    // ── Search input ──────────────────────────────────────────────────────────
    // Enter: exact-match search through the workspace, plus code search.
    let submit: Rc<dyn Fn()> = Rc::new({
        let state2 = state.clone();
        move || {
            let q = query.get_untracked();
            if !q.trim().is_empty() {
                // Push to history (deduplicate head, cap 50)
                search_history.update(|h| {
                    h.retain(|s| s != &q);
                    h.insert(0, q.clone());
                    h.truncate(50);
                });
                history_idx.set(None);
            }
            let root = state2.project.workspace_root.get_untracked();
            perform_search(
                state2.clone(),
                is_searching,
                root,
                use_regex,
                case_sensitive,
                whole_word,
                open_editors_only,
                include_glob,
                exclude_glob,
            );
            crate::code_search::run_search(&state2.project, &q);
        }
    });
    let search_bar = {
        container(
            stack((
                text_input(query)
                    .placeholder("Search in files...")
                    .style(move |s| {
                        let p = theme.get().palette;
                        s.flex_grow(1.0)
                            .min_width(0.0)
                            .background(p.bg_elevated)
                            .border(1.0)
                            .border_color(p.border)
                            .border_radius(4.0)
                            .color(p.text_primary)
                            .padding_horiz(8.0)
                            .padding_vert(6.0)
                            .font_size(13.0)
                    })
                    // Enter goes through `on_enter`: the text input consumes the
                    // key itself, so a KeyDown listener on it never sees Enter.
                    .on_enter({
                        let submit = submit.clone();
                        move || submit()
                    })
                    .on_event_stop(floem::event::EventListener::KeyDown, move |event| {
                        if let floem::event::Event::KeyDown(ke) = event {
                            use floem::keyboard::{Key, NamedKey};
                            match &ke.key.logical_key {
                                Key::Named(NamedKey::ArrowUp) => {
                                    let hist = search_history.get_untracked();
                                    if hist.is_empty() {
                                        return;
                                    }
                                    let next = match history_idx.get_untracked() {
                                        None => 0,
                                        Some(i) => (i + 1).min(hist.len() - 1),
                                    };
                                    history_idx.set(Some(next));
                                    query.set(hist[next].clone());
                                }
                                Key::Named(NamedKey::ArrowDown) => {
                                    let hist = search_history.get_untracked();
                                    match history_idx.get_untracked() {
                                        None | Some(0) => {
                                            history_idx.set(None);
                                            query.set(String::new());
                                        }
                                        Some(i) => {
                                            let next = i - 1;
                                            if next < hist.len() {
                                                history_idx.set(Some(next));
                                                query.set(hist[next].clone());
                                            } else {
                                                history_idx.set(None);
                                                query.set(String::new());
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }),
                opt_regex,
                opt_case,
                opt_word,
                opt_open_only,
            ))
            .style(|s| s.flex_row().items_center().gap(4.0).width_full()),
        )
        .style(|s| s.padding_horiz(8.0).padding_vert(4.0).width_full())
    };

    // ── File glob filters ───────────────────────────────────────────────
    let glob_bar = container(
        stack((
            text_input(include_glob)
                .placeholder("Include: *.rs, src/**")
                .style(move |s| {
                    let p = theme.get().palette;
                    s.flex_grow(1.0)
                        .min_width(0.0)
                        .background(p.bg_elevated)
                        .border(1.0)
                        .border_color(p.border)
                        .border_radius(4.0)
                        .color(p.text_primary)
                        .padding_horiz(6.0)
                        .padding_vert(4.0)
                        .font_size(11.0)
                }),
            text_input(exclude_glob)
                .placeholder("Exclude: target/, *.lock")
                .style(move |s| {
                    let p = theme.get().palette;
                    s.flex_grow(1.0)
                        .min_width(0.0)
                        .background(p.bg_elevated)
                        .border(1.0)
                        .border_color(p.border)
                        .border_radius(4.0)
                        .color(p.text_primary)
                        .padding_horiz(6.0)
                        .padding_vert(4.0)
                        .font_size(11.0)
                }),
        ))
        .style(|s| s.flex_row().gap(4.0).width_full()),
    )
    .style(|s| s.padding_horiz(8.0).padding_bottom(4.0).width_full());

    // ── Code search controls ─────────────────────────────────────────────────
    // The title and its buttons share one row; the status text gets a row of
    // its own. It used to sit in that row too, as the only item allowed to
    // shrink to zero width (`min_width(0)` + `flex_grow`). Floem labels wrap by
    // default and size their text box to the full text, so the title and both
    // buttons took what they needed first and a long status was left with
    // whatever remained of a narrow sidebar: nothing, and a label with no width
    // wraps one character per line. On its own row it is as wide as the panel.
    let code_search_bar = {
        let search_state = state.clone();
        let reindex_state = state.clone();
        container(
            stack((
                stack((
                    label(|| "Code search").style(move |s| {
                        let p = theme.get().palette;
                        s.flex_grow(1.0)
                            .min_width(0.0)
                            .font_size(font::CAPTION)
                            .color(p.accent)
                            .font_weight(floem::text::Weight::BOLD)
                    }),
                    code_search_button(
                        theme,
                        code_enabled,
                        true,
                        || "Search".to_string(),
                        || false,
                        move || {
                            crate::code_search::run_search(
                                &search_state.project,
                                &query.get_untracked(),
                            );
                        },
                    ),
                    code_search_button(
                        theme,
                        code_enabled,
                        false,
                        move || {
                            if code_building.get() {
                                "Reindexing…".to_string()
                            } else {
                                "Reindex".to_string()
                            }
                        },
                        move || code_building.get(),
                        move || crate::code_search::start_build(&reindex_state.project),
                    ),
                ))
                .style(|s| s.flex_row().items_center().gap(space::SM).width_full()),
                label(move || code_status.get()).style(move |s| {
                    let p = theme.get().palette;
                    s.width_full()
                        .min_width(0.0)
                        .font_size(font::CAPTION)
                        .color(if code_building.get() {
                            p.warning
                        } else if code_enabled {
                            p.text_secondary
                        } else {
                            p.text_muted
                        })
                }),
                label(move || code_notice.get().map(|n| n.text).unwrap_or_default()).style(
                    move |s| {
                        let p = theme.get().palette;
                        let notice = code_notice.get();
                        s.width_full()
                            .min_width(0.0)
                            .font_size(font::CAPTION)
                            .color(if notice.as_ref().is_some_and(|n| n.is_error) {
                                p.error
                            } else {
                                p.text_muted
                            })
                            .apply_if(notice.is_none(), |s| s.display(floem::style::Display::None))
                    },
                ),
            ))
            .style(|s| s.flex_col().width_full().gap(space::XS)),
        )
        .style(|s| {
            s.padding_horiz(space::MD)
                .padding_bottom(space::XS)
                .width_full()
        })
    };

    let code_results_view = {
        let open_file = state.editor.open_file;
        let goto_line = state.editor.goto_line;
        // The signal, not the engine: `CodeSearch::root` takes the index lock,
        // which a commit or a root switch can hold for a while, and this runs
        // on the UI thread for every hit drawn.
        let workspace_root = state.project.workspace_root;
        container(
            scroll(
                dyn_stack(
                    move || safe_get(code_results, Vec::new()),
                    |hit| {
                        (
                            hit.file.clone(),
                            hit.start_line,
                            hit.end_line,
                            hit.snippet.clone(),
                        )
                    },
                    move |hit| {
                        let place = format!(
                            "{}:{}",
                            display_path(&workspace_root.get_untracked(), &hit.file),
                            hit.start_line
                        );
                        let preview = snippet_preview(&hit.snippet);
                        let path = std::path::PathBuf::from(&hit.file);
                        let line = hit.start_line as u32;
                        let hovered = create_rw_signal(false);
                        container(
                            stack((
                                label(move || place.clone()).style(move |s| {
                                    s.width_full()
                                        .min_width(0.0)
                                        .font_size(font::CAPTION)
                                        .color(theme.get().palette.accent)
                                        .text_ellipsis()
                                }),
                                v_stack_from_iter(preview.into_iter().map(|text| {
                                    label(move || text.clone()).style(move |s| {
                                        s.width_full()
                                            .min_width(0.0)
                                            .font_size(font::CAPTION)
                                            .font_family(
                                                "JetBrains Mono, Fira Code, monospace".to_string(),
                                            )
                                            .color(theme.get().palette.text_secondary)
                                            .text_ellipsis()
                                    })
                                }))
                                .style(|s| s.width_full()),
                            ))
                            .style(|s| s.flex_col().width_full().gap(space::XXS)),
                        )
                        .style(move |s| {
                            let p = theme.get().palette;
                            s.padding_horiz(space::MD)
                                .padding_vert(space::XS)
                                .width_full()
                                .cursor(floem::style::CursorStyle::Pointer)
                                .background(if hovered.get() {
                                    p.bg_elevated
                                } else {
                                    floem::peniko::Color::TRANSPARENT
                                })
                        })
                        .on_click_stop(move |_| {
                            open_file.set(Some(path.clone()));
                            goto_line.set(line);
                        })
                        .on_event_stop(floem::event::EventListener::PointerEnter, move |_| {
                            hovered.set(true);
                        })
                        .on_event_stop(
                            floem::event::EventListener::PointerLeave,
                            move |_| {
                                hovered.set(false);
                            },
                        )
                    },
                )
                .style(|s| s.flex_col().width_full()),
            )
            .style(|s| s.width_full().max_height(CODE_RESULTS_MAX_HEIGHT)),
        )
        .style(move |s| {
            let p = theme.get().palette;
            s.width_full()
                .padding_bottom(space::XS)
                .border_bottom(stroke::HAIRLINE)
                .border_color(p.border.with_alpha(0.25))
                .apply_if(code_results.get().is_empty(), |s| {
                    s.display(floem::style::Display::None)
                })
        })
    };

    // ── Replace input (shown when replace_open) ───────────────────────────────
    let replace_bar = {
        let state3 = state.clone();
        container(
            stack((
                text_input(replace_text)
                    .placeholder("Replace with...")
                    .style(move |s| {
                        let p = theme.get().palette;
                        s.flex_grow(1.0)
                            .min_width(0.0)
                            .background(p.bg_elevated)
                            .border(1.0)
                            .border_color(p.border)
                            .border_radius(4.0)
                            .color(p.text_primary)
                            .padding_horiz(8.0)
                            .padding_vert(6.0)
                            .font_size(13.0)
                    }),
                container(label(|| "Replace All"))
                    .style(move |s| {
                        let p = theme.get().palette;
                        s.padding_horiz(8.0)
                            .padding_vert(5.0)
                            .border_radius(4.0)
                            .font_size(11.0)
                            .cursor(floem::style::CursorStyle::Pointer)
                            .color(p.bg_base)
                            .background(p.accent)
                            .hover(|s| s.background(theme.get().palette.accent_hover))
                    })
                    .on_click_stop(move |_| {
                        perform_replace_all(
                            state3.workbench.search_results.get(),
                            query.get(),
                            replace_text.get(),
                            replace_status,
                            ReplaceOptions {
                                regex: use_regex.get(),
                                case_sensitive: case_sensitive.get(),
                                whole_word: whole_word.get(),
                            },
                            state3.project.code_search_if_enabled(),
                        );
                    }),
            ))
            .style(|s| s.flex_row().items_center().gap(4.0).width_full()),
        )
        .style(move |s| {
            s.padding_horiz(8.0)
                .padding_vert(4.0)
                .width_full()
                .apply_if(!replace_open.get(), |s| {
                    s.display(floem::style::Display::None)
                })
        })
    };

    // Replace status
    let status_label = label(move || replace_status.get()).style(move |s| {
        let p = theme.get().palette;
        s.font_size(11.0)
            .color(p.success)
            .padding_horiz(12.0)
            .padding_vert(3.0)
            .apply_if(replace_status.get().is_empty(), |s| {
                s.display(floem::style::Display::None)
            })
    });

    // ── Flat results list (with keyboard selection highlighting) ──────────────
    let flat_results_view = {
        let state_flat = state.clone();
        dyn_stack(
            move || {
                safe_get(results, Vec::new())
                    .into_iter()
                    .enumerate()
                    .collect::<Vec<_>>()
            },
            |(i, _)| *i,
            move |(i, r)| {
                let path_str = r
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                let is_selected = move || selected_idx.get() == Some(i);
                let path = r.path.clone();
                let line = r.line;
                let content_text = r.content.trim().to_string();
                let s = state_flat.clone();
                container(
                    stack((
                        label(move || format!("{}:{}", path_str, r.line + 1)).style(move |s| {
                            let p = theme.get().palette;
                            s.font_size(10.0).color(p.accent).padding_right(6.0)
                        }),
                        label(move || content_text.clone()).style(move |s| {
                            let p = theme.get().palette;
                            s.font_size(11.0).color(p.text_primary).flex_grow(1.0)
                        }),
                    ))
                    .style(|s| s.flex_row().items_center()),
                )
                .style(move |s| {
                    let p = theme.get().palette;
                    s.padding_horiz(8.0)
                        .padding_vert(3.0)
                        .width_full()
                        .cursor(floem::style::CursorStyle::Pointer)
                        .apply_if(is_selected(), |s| s.background(p.bg_elevated))
                        .hover(|s| s.background(p.bg_elevated))
                })
                .on_click_stop(move |_| {
                    selected_idx.set(Some(i));
                    s.editor.open_file.set(Some(path.clone()));
                    s.editor.goto_line.set(line as u32);
                })
            },
        )
        .style(|s: floem::style::Style| s.flex_col().width_full())
    };

    // ── Tree results list (grouped by file) ───────────────────────────────────
    let grouped_results: floem::reactive::Memo<Vec<(std::path::PathBuf, Vec<SearchResult>)>> =
        create_memo(move |_| {
            let all = results.get();
            let mut map: std::collections::BTreeMap<std::path::PathBuf, Vec<SearchResult>> =
                std::collections::BTreeMap::new();
            for r in all {
                map.entry(r.path.clone()).or_default().push(r);
            }
            map.into_iter().collect()
        });

    let tree_results_view = {
        let state4 = state.clone();
        dyn_stack(
            move || {
                // Flatten: for each file group, emit a header item then each match item.
                let mut items: Vec<(String, Option<SearchResult>)> = Vec::new();
                for (path, matches) in safe_get_memo(grouped_results, Vec::new()) {
                    let _fname = path
                        .file_name()
                        .map(|n| n.to_string_lossy().to_string())
                        .unwrap_or_else(|| path.display().to_string());
                    items.push((format!("__file__{}", path.display()), None));
                    for m in matches {
                        items.push((
                            format!("{}:{}:{}", m.path.display(), m.line, m.content),
                            Some(m),
                        ));
                    }
                }
                items
            },
            |(key, _)| key.clone(),
            {
                let state5 = state4.clone();
                move |(key, result_opt): (String, Option<SearchResult>)| {
                    if key.starts_with("__file__") {
                        // File header row
                        let file_path = key.strip_prefix("__file__").unwrap_or("").to_string();
                        let display_name = std::path::Path::new(&file_path)
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| file_path.clone());
                        let match_count_for_file = grouped_results
                            .get_untracked()
                            .iter()
                            .find(|(p, _)| p.display().to_string() == file_path)
                            .map(|(_, v)| v.len())
                            .unwrap_or(0);
                        container(
                            stack((
                                label(move || format!("📄 {display_name}")),
                                label(move || format!("  ({match_count_for_file})")),
                            ))
                            .style(|s| s.items_center()),
                        )
                        .style(move |s| {
                            let p = theme.get().palette;
                            s.width_full()
                                .padding_horiz(8.0)
                                .padding_vert(5.0)
                                .font_size(12.0)
                                .color(p.accent)
                                .font_weight(floem::text::Weight::BOLD)
                                .background(p.bg_elevated.with_alpha(0.3))
                                .border_bottom(1.0)
                                .border_color(p.border.with_alpha(0.2))
                        })
                        .into_any()
                    } else if let Some(res) = result_opt {
                        // Match result row (indented)
                        let path = res.path.clone();
                        let line = res.line;
                        let content = res.content.trim().to_string();
                        let hovered = create_rw_signal(false);
                        let s = state5.clone();

                        container(
                            stack((
                                label(move || format!("  L{line}: ")).style(move |s| {
                                    s.font_size(11.0)
                                        .color(theme.get().palette.text_muted)
                                        .min_width(50.0)
                                }),
                                label(move || content.clone()).style(move |s| {
                                    s.font_size(12.0)
                                        .color(theme.get().palette.text_primary)
                                        .flex_grow(1.0)
                                }),
                            ))
                            .style(|s| s.items_center()),
                        )
                        .style(move |_s| {
                            let p = theme.get().palette;
                            _s.width_full()
                                .padding_left(20.0)
                                .padding_right(8.0)
                                .padding_vert(3.0)
                                .background(if hovered.get() {
                                    p.bg_elevated
                                } else {
                                    floem::peniko::Color::TRANSPARENT
                                })
                                .cursor(floem::style::CursorStyle::Pointer)
                        })
                        .on_click_stop(move |_| {
                            s.editor.open_file.set(Some(path.clone()));
                            s.editor.goto_line.set(line as u32);
                        })
                        .on_event_stop(floem::event::EventListener::PointerEnter, move |_| {
                            hovered.set(true);
                        })
                        .on_event_stop(floem::event::EventListener::PointerLeave, move |_| {
                            hovered.set(false);
                        })
                        .into_any()
                    } else {
                        container(label(|| "")).into_any()
                    }
                }
            },
        )
        .style(|s: floem::style::Style| s.flex_col().width_full())
    };

    // ── Status / searching label ──────────────────────────────────────────────
    let searching_label = label(move || {
        if is_searching.get() {
            "Searching...".to_string()
        } else if results.get().is_empty() && !query.get().is_empty() {
            "No results found.".to_string()
        } else if results.get().is_empty() && query.get().is_empty() {
            "Enter a search query above to find across files.".to_string()
        } else {
            String::new()
        }
    })
    .style(move |s| {
        s.font_size(12.0)
            .color(theme.get().palette.text_muted)
            .padding(12.0)
            .apply_if(!results.get().is_empty() && !is_searching.get(), |s| {
                s.display(floem::style::Display::None)
            })
    });

    // ── Combine flat + tree into a conditional container ─────────────────────
    // We wrap both in a container and show/hide based on tree_view signal.
    let flat_container =
        container(stack((flat_results_view, searching_label)).style(|s| s.flex_col().width_full()))
            .style(move |s| {
                s.flex_col()
                    .width_full()
                    .apply_if(tree_view.get(), |s| s.display(floem::style::Display::None))
            });

    let tree_container = container(tree_results_view).style(move |s| {
        s.flex_col()
            .width_full()
            .apply_if(!tree_view.get(), |s| s.display(floem::style::Display::None))
    });

    let results_inner =
        scroll(stack((flat_container, tree_container)).style(|s| s.flex_col().width_full()))
            .style(|s| s.flex_grow(1.0).min_height(0.0).width_full())
            .keyboard_navigable();

    // ── Keyboard navigation wrapper ───────────────────────────────────────────
    let results_area = container(results_inner)
        .on_event_stop(floem::event::EventListener::KeyDown, move |event| {
            if let floem::event::Event::KeyDown(e) = event {
                use floem::keyboard::NamedKey;
                let total = results.get().len();
                match e.key.logical_key {
                    floem::keyboard::Key::Named(NamedKey::ArrowDown) => {
                        selected_idx.update(|i| {
                            *i = Some(match *i {
                                None => 0,
                                Some(n) => (n + 1).min(total.saturating_sub(1)),
                            });
                        });
                    }
                    floem::keyboard::Key::Named(NamedKey::ArrowUp) => {
                        selected_idx.update(|i| {
                            *i = Some(match *i {
                                None => 0,
                                Some(n) => n.saturating_sub(1),
                            });
                        });
                    }
                    floem::keyboard::Key::Named(NamedKey::Enter) => {
                        if let Some(idx) = selected_idx.get() {
                            if let Some(r) = results.get().get(idx).cloned() {
                                state.editor.open_file.set(Some(r.path.clone()));
                                state.editor.goto_line.set(r.line as u32 + 1);
                            }
                        }
                    }
                    _ => {}
                }
            }
        })
        .keyboard_navigable()
        .style(|s| s.flex_grow(1.0).min_height(0.0).width_full());

    stack((
        header,
        count_label,
        search_bar,
        glob_bar,
        code_search_bar,
        code_results_view,
        replace_bar,
        status_label,
        results_area,
    ))
    .style(move |s| {
        let p = theme.get().palette;
        s.flex_col()
            .width_full()
            .height_full()
            .background(p.bg_panel)
    })
}

/// A small button for the code search row. Hidden when code search is turned
/// off; `busy` dims it (the click is still delivered, the action decides).
fn code_search_button(
    theme: RwSignal<PhazeTheme>,
    enabled: bool,
    primary: bool,
    text: impl Fn() -> String + 'static,
    busy: impl Fn() -> bool + 'static,
    on_click: impl Fn() + 'static,
) -> impl IntoView {
    container(label(text))
        .style(move |s| {
            let p = theme.get().palette;
            let filled = primary && !busy();
            s.padding_horiz(space::MD)
                .padding_vert(space::XS)
                .border_radius(radius::SM)
                .font_size(font::CAPTION)
                .flex_shrink(0.0)
                .cursor(floem::style::CursorStyle::Pointer)
                .color(if filled { p.bg_base } else { p.text_primary })
                .background(if filled { p.accent } else { p.bg_elevated })
                .border(stroke::HAIRLINE)
                .border_color(if filled { p.accent } else { p.border })
                .apply_if(!enabled, |s| s.display(floem::style::Display::None))
        })
        .on_click_stop(move |_| on_click())
}

#[allow(clippy::too_many_arguments)]
fn perform_search(
    state: IdeState,
    is_searching: RwSignal<bool>,
    root: std::path::PathBuf,
    use_regex: RwSignal<bool>,
    case_sensitive: RwSignal<bool>,
    whole_word: RwSignal<bool>,
    open_editors_only: RwSignal<bool>,
    include_glob: RwSignal<String>,
    exclude_glob: RwSignal<String>,
) {
    let query = state.workbench.search_query.get();
    if query.is_empty() {
        return;
    }

    is_searching.set(true);
    state.workbench.search_results.set(vec![]);

    let regex = use_regex.get();
    let case_sens = case_sensitive.get();
    let word = whole_word.get();
    let open_only = open_editors_only.get();
    let include = include_glob.get();
    let exclude = exclude_glob.get();
    // Capture open tabs for filtering (only if open_only is enabled)
    let open_tab_paths: Vec<std::path::PathBuf> = if open_only {
        state.editor.open_tabs.get()
    } else {
        vec![]
    };
    let (tx, rx) = std::sync::mpsc::channel();

    std::thread::spawn(move || {
        let mut found = Vec::new();

        let mut rg_args = vec![
            "--line-number".to_string(),
            "--no-heading".to_string(),
            "--color=never".to_string(),
        ];
        if !case_sens {
            rg_args.push("--ignore-case".to_string());
        }
        if word {
            rg_args.push("--word-regexp".to_string());
        }
        if !regex {
            rg_args.push("--fixed-strings".to_string());
        }
        // Apply glob filters
        for part in include
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            rg_args.push("--glob".to_string());
            rg_args.push(part.to_string());
        }
        for part in exclude
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
        {
            rg_args.push("--glob".to_string());
            rg_args.push(format!("!{part}"));
        }
        rg_args.push("-e".to_string());
        rg_args.push(query.clone());

        let rg_result = phazeai_core::process::std_command("rg")
            .args(&rg_args)
            .current_dir(&root)
            .output();

        if let Ok(output) = rg_result {
            let text = String::from_utf8_lossy(&output.stdout);
            for line in text.lines().take(500) {
                let parts: Vec<&str> = line.splitn(3, ':').collect();
                if parts.len() == 3 {
                    if let Ok(line_num) = parts[1].parse::<usize>() {
                        found.push(SearchResult {
                            path: root.join(parts[0]),
                            line: line_num,
                            content: parts[2].to_string(),
                        });
                    }
                }
            }
        } else {
            // Fallback: walkdir + string search
            for entry in walkdir::WalkDir::new(&root)
                .into_iter()
                .filter_entry(|e| {
                    let n = e.file_name().to_string_lossy();
                    !n.starts_with('.') && n != "target" && n != "node_modules" && n != ".git"
                })
                .flatten()
            {
                if !entry.file_type().is_file() {
                    continue;
                }
                if let Ok(content) = std::fs::read_to_string(entry.path()) {
                    for (i, line_text) in content.lines().enumerate() {
                        let matches = if case_sens {
                            line_text.contains(&query)
                        } else {
                            line_text.to_lowercase().contains(&query.to_lowercase())
                        };
                        if matches {
                            found.push(SearchResult {
                                path: entry.path().to_path_buf(),
                                line: i + 1,
                                content: line_text.to_string(),
                            });
                            if found.len() >= 500 {
                                break;
                            }
                        }
                    }
                }
                if found.len() >= 500 {
                    break;
                }
            }
        }
        // Filter to open editors only if requested
        if open_only && !open_tab_paths.is_empty() {
            found.retain(|r| open_tab_paths.contains(&r.path));
        }
        let _ = tx.send(found);
    });

    let results_sig = state.workbench.search_results;
    // create_ext_action avoids leaking a new signal+effect on every search invocation
    let on_results = create_ext_action(Scope::current(), move |found: Vec<SearchResult>| {
        results_sig.set(found);
        is_searching.set(false);
    });
    std::thread::spawn(move || {
        if let Ok(found) = rx.recv() {
            on_results(found);
        }
    });
}

/// The Search panel's toggles for Replace All.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplaceOptions {
    /// `find` is a regular expression (otherwise literal text).
    pub regex: bool,
    pub case_sensitive: bool,
    /// Only whole words, as the search's `--word-regexp` finds them.
    pub whole_word: bool,
}

/// One file's text after Replace All, and how many matches were replaced.
/// It replaces exactly what the search found: the same regex or literal
/// text, case rule and whole-word rule. In regex mode `$1` / `${name}` in the
/// replacement name groups; a literal replacement is used as typed, `$`
/// included. An invalid regex changes nothing.
pub fn replace_in_text(
    content: &str,
    find: &str,
    replace: &str,
    opts: ReplaceOptions,
) -> (String, usize) {
    if find.is_empty() {
        return (content.to_string(), 0);
    }
    let pattern = if opts.regex {
        find.to_string()
    } else {
        regex::escape(find)
    };
    let pattern = if opts.whole_word {
        format!(r"\b(?:{pattern})\b")
    } else {
        pattern
    };
    let Ok(re) = regex::RegexBuilder::new(&pattern)
        .case_insensitive(!opts.case_sensitive)
        .build()
    else {
        return (content.to_string(), 0);
    };
    let count = re.find_iter(content).count();
    let replaced = if opts.regex {
        re.replace_all(content, replace)
    } else {
        re.replace_all(content, regex::NoExpand(replace))
    };
    (replaced.into_owned(), count)
}

fn perform_replace_all(
    results: Vec<SearchResult>,
    find: String,
    replace: String,
    status: RwSignal<String>,
    opts: ReplaceOptions,
    code_search: Option<CodeSearch>,
) {
    if find.is_empty() {
        return;
    }

    // Collect unique file paths
    let mut files: std::collections::HashSet<std::path::PathBuf> = std::collections::HashSet::new();
    for r in &results {
        files.insert(r.path.clone());
    }

    let find2 = find.clone();
    let replace2 = replace.clone();
    let (tx, rx) = std::sync::mpsc::channel::<String>();

    std::thread::spawn(move || {
        let mut replaced_files = 0usize;
        let mut replaced_count = 0usize;

        for path in files {
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };

            let (new_content, count) = replace_in_text(&content, &find2, &replace2, opts);
            replaced_count += count;

            if new_content != content && std::fs::write(&path, new_content).is_ok() {
                replaced_files += 1;
                if let Some(search) = &code_search {
                    crate::code_search::refresh_saved_file(search, &path);
                }
            }
        }

        let _ = tx.send(format!(
            "Replaced {replaced_count} occurrence(s) in {replaced_files} file(s)"
        ));
    });

    let on_done = create_ext_action(Scope::current(), move |msg: String| {
        status.set(msg);
    });
    std::thread::spawn(move || {
        if let Ok(msg) = rx.recv() {
            on_done(msg);
        }
    });
}
