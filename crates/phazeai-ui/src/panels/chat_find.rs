//! Search inside the chat: a find bar over the conversation (the search
//! button in the chat header, or Ctrl+F while the chat has focus). Matching
//! messages get an accent outline, the current one a stronger one, and it is
//! scrolled into view; Enter / ↓ goes to the next (newer) match, Shift+Enter
//! / ↑ to the previous, Escape closes. Matching ignores case.
//!
//! Past conversations are searched from the History list (by what was said
//! in them, not only their titles: `ConversationStore::search_content`);
//! opening one found that way opens this bar on the same words.

use std::time::Duration;

use floem::{
    action::exec_after,
    event::{Event, EventListener},
    keyboard::{Key, Modifiers, NamedKey},
    reactive::{create_effect, create_rw_signal, RwSignal, SignalGet, SignalUpdate},
    views::{container, label, stack, text_input, Decorators},
    IntoView, View,
};
use phazeai_core::context::contains_ignore_case;

use super::chat::ChatMessage;
use crate::components::icon::{icons, phaze_icon};
use crate::theme::PhazeTheme;

/// The find bar's state. `Copy`, like the signals it holds.
#[derive(Clone, Copy)]
pub struct FindState {
    pub open: RwSignal<bool>,
    pub query: RwSignal<String>,
    /// Indexes (into the message list) of the messages that match.
    pub matches: RwSignal<Vec<usize>>,
    /// Which of `matches` is the current one.
    pub current: RwSignal<usize>,
    /// Bumped on every move to a match, so the current one is scrolled to
    /// even when it is the same message as before.
    pub jump: RwSignal<u64>,
}

impl FindState {
    pub fn new() -> Self {
        FindState {
            open: create_rw_signal(false),
            query: create_rw_signal(String::new()),
            matches: create_rw_signal(Vec::new()),
            current: create_rw_signal(0),
            jump: create_rw_signal(0),
        }
    }

    /// Keep `matches` up to date with the messages and the query. A new query
    /// starts at the newest match; new messages keep the current match.
    pub fn follow(self, messages: RwSignal<Vec<ChatMessage>>) {
        create_effect(move |prev: Option<(bool, String)>| {
            let open = self.open.get();
            let query = self.query.get();
            let found = if open {
                messages.with_matches(&query)
            } else {
                Vec::new()
            };
            let new_query = prev.as_ref() != Some(&(open, query.clone()));
            let len = found.len();
            self.matches.set(found);
            if new_query {
                self.current.set(len.saturating_sub(1));
                self.jump.update(|n| *n = n.wrapping_add(1));
            } else if self.current.get_untracked() >= len {
                self.current.set(len.saturating_sub(1));
            }
            (open, query)
        });
    }

    /// Open the bar on `query` (from a History search).
    pub fn open_on(self, query: &str) {
        self.query.set(query.to_string());
        self.open.set(true);
    }

    pub fn close(self) {
        self.open.set(false);
    }

    /// Go to the next (`forward`) or previous match, wrapping around.
    pub fn step(self, forward: bool) {
        let total = self.matches.get_untracked().len();
        self.current.update(|c| *c = step(*c, total, forward));
        self.jump.update(|n| *n = n.wrapping_add(1));
    }

    /// (is a match, is the current match) for message `index`.
    pub fn mark(self, index: usize) -> (bool, bool) {
        if !self.open.get() {
            return (false, false);
        }
        let matches = self.matches.get();
        let current = matches.get(self.current.get()).copied();
        (matches.contains(&index), current == Some(index))
    }
}

impl Default for FindState {
    fn default() -> Self {
        Self::new()
    }
}

trait WithMatches {
    fn with_matches(&self, query: &str) -> Vec<usize>;
}

impl WithMatches for RwSignal<Vec<ChatMessage>> {
    fn with_matches(&self, query: &str) -> Vec<usize> {
        floem::reactive::SignalWith::with(self, |list| matching_messages(list, query))
    }
}

/// Indexes of the messages whose text contains `query`, ignoring case. A
/// blank query matches nothing; so does a message still being written with
/// no text yet.
pub fn matching_messages(messages: &[ChatMessage], query: &str) -> Vec<usize> {
    let query = query.trim();
    if query.is_empty() {
        return Vec::new();
    }
    messages
        .iter()
        .enumerate()
        .filter(|(_, m)| contains_ignore_case(&m.content, query))
        .map(|(i, _)| i)
        .collect()
}

/// The next or previous of `total` matches after `current`, wrapping.
pub fn step(current: usize, total: usize, forward: bool) -> usize {
    if total == 0 {
        return 0;
    }
    let current = current.min(total - 1);
    if forward {
        (current + 1) % total
    } else {
        (current + total - 1) % total
    }
}

/// "3 of 12", "No matches", or nothing for an empty query.
pub fn count_label(current: usize, total: usize, query: &str) -> String {
    if query.trim().is_empty() {
        String::new()
    } else if total == 0 {
        "No matches".into()
    } else {
        format!("{} of {total}", current.min(total - 1) + 1)
    }
}

/// Scroll a message into view when it becomes the current match.
pub trait ScrollWhenCurrent: View + Sized {
    fn scroll_when_current(self, find: FindState, index: usize) -> Self {
        let id = self.id();
        create_effect(move |_| {
            let _ = find.jump.get();
            if find.mark(index).1 {
                exec_after(Duration::from_millis(30), move |_| id.scroll_to(None));
            }
        });
        self
    }
}

impl<V: View> ScrollWhenCurrent for V {}

/// Whether a key press is the chat's "find" shortcut (Ctrl+F, or Cmd+F on a
/// Mac).
pub fn is_find_shortcut(key: &Key, mods: Modifiers) -> bool {
    let command = mods.contains(Modifiers::CONTROL) || mods.contains(Modifiers::META);
    command
        && !mods.contains(Modifiers::SHIFT)
        && !mods.contains(Modifiers::ALT)
        && matches!(key, Key::Character(c) if c.eq_ignore_ascii_case("f"))
}

fn icon_button(
    icon: &'static str,
    theme: RwSignal<PhazeTheme>,
    on_click: impl Fn() + 'static,
) -> impl IntoView {
    let hov = create_rw_signal(false);
    container(phaze_icon(icon, 11.0, move |p| p.text_secondary, theme))
        .style(move |s| {
            let p = theme.get().palette;
            s.padding(4.0)
                .border_radius(4.0)
                .cursor(floem::style::CursorStyle::Pointer)
                .apply_if(hov.get(), |s| s.background(p.bg_elevated))
        })
        .on_event_stop(EventListener::PointerEnter, move |_| hov.set(true))
        .on_event_stop(EventListener::PointerLeave, move |_| hov.set(false))
        .on_click_stop(move |_| on_click())
}

/// The find bar, shown while `find.open`.
pub fn find_bar(find: FindState, theme: RwSignal<PhazeTheme>) -> impl IntoView {
    let input = text_input(find.query)
        .placeholder("Search this chat")
        .style(move |s| {
            let p = theme.get().palette;
            s.flex_grow(1.0)
                .min_width(0.0)
                .font_size(12.0)
                .padding_horiz(8.0)
                .padding_vert(4.0)
                .border(1.0)
                .border_radius(4.0)
                .border_color(p.glass_border)
                .background(p.bg_deep)
                .color(p.text_primary)
        })
        .on_event_stop(EventListener::KeyDown, move |e| {
            if let Event::KeyDown(ke) = e {
                match &ke.key.logical_key {
                    Key::Named(NamedKey::Enter) => {
                        find.step(!ke.modifiers.contains(Modifiers::SHIFT))
                    }
                    Key::Named(NamedKey::ArrowDown) => find.step(true),
                    Key::Named(NamedKey::ArrowUp) => find.step(false),
                    Key::Named(NamedKey::Escape) => find.close(),
                    _ => {}
                }
            }
        });
    let input_id = input.id();
    create_effect(move |was_open: Option<bool>| {
        let open = find.open.get();
        if open && was_open != Some(true) {
            exec_after(Duration::from_millis(20), move |_| input_id.request_focus());
        } else if !open && was_open == Some(true) {
            input_id.clear_focus();
        }
        open
    });

    let count = label(move || {
        count_label(
            find.current.get(),
            find.matches.get().len(),
            &find.query.get(),
        )
    })
    .style(move |s| {
        let p = theme.get().palette;
        let none = !find.query.get().trim().is_empty() && find.matches.get().is_empty();
        s.font_size(11.0)
            .min_width(64.0)
            .color(if none { p.error } else { p.text_muted })
    });

    container(
        stack((
            input,
            count,
            icon_button(icons::CHEVRON_UP, theme, move || find.step(false)),
            icon_button(icons::CHEVRON_DOWN, theme, move || find.step(true)),
            icon_button(icons::CLOSE, theme, move || find.close()),
        ))
        .style(|s| s.items_center().gap(6.0).width_full()),
    )
    .style(move |s| {
        let p = theme.get().palette;
        s.width_full()
            .padding_horiz(10.0)
            .padding_vert(6.0)
            .border_bottom(1.0)
            .border_color(p.glass_border)
            .background(p.glass_bg)
            .apply_if(!find.open.get(), |s| s.display(floem::style::Display::None))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::panels::chat::ChatRole;

    fn msg(role: ChatRole, text: &str) -> ChatMessage {
        ChatMessage {
            role,
            content: text.into(),
            loading: false,
            is_error: false,
        }
    }

    #[test]
    fn finds_the_messages_that_mention_the_words() {
        let list = vec![
            msg(ChatRole::Assistant, "Welcome to PhazeAI."),
            msg(ChatRole::User, "Why does the Parser drop tabs?"),
            msg(ChatRole::Tool, "grep: 3 results in parser.rs"),
            msg(ChatRole::Assistant, "The lexer skips them."),
        ];
        assert_eq!(matching_messages(&list, "PARSER"), [1, 2]);
        assert_eq!(matching_messages(&list, "  lexer "), [3]);
        assert!(matching_messages(&list, "").is_empty());
        assert!(matching_messages(&list, "   ").is_empty());
        assert!(matching_messages(&list, "compiler").is_empty());
    }

    #[test]
    fn moving_between_matches_wraps_around() {
        assert_eq!(step(0, 3, true), 1);
        assert_eq!(step(2, 3, true), 0);
        assert_eq!(step(0, 3, false), 2);
        assert_eq!(step(5, 3, false), 1, "a stale index is clamped first");
        assert_eq!(step(0, 0, true), 0);
        assert_eq!(count_label(1, 12, "x"), "2 of 12");
        assert_eq!(count_label(9, 3, "x"), "3 of 3");
        assert_eq!(count_label(0, 0, "x"), "No matches");
        assert_eq!(count_label(0, 0, "  "), "");
    }

    #[test]
    fn the_bar_follows_the_conversation() {
        let messages = create_rw_signal(vec![
            msg(ChatRole::User, "fix the parser"),
            msg(ChatRole::Assistant, "parser fixed"),
            msg(ChatRole::User, "thanks"),
        ]);
        let find = FindState::new();
        find.follow(messages);
        // Closed: nothing is marked, whatever the query.
        find.query.set("parser".into());
        assert!(find.matches.get_untracked().is_empty());
        assert_eq!(find.mark(0), (false, false));
        // Open: both matches, starting at the newest.
        find.open.set(true);
        assert_eq!(find.matches.get_untracked(), [0, 1]);
        assert_eq!(find.mark(1), (true, true));
        assert_eq!(find.mark(0), (true, false));
        assert_eq!(find.mark(2), (false, false));
        find.step(true);
        assert_eq!(find.mark(0), (true, true), "wraps to the oldest");
        // A new message that matches keeps the current one.
        messages.update(|l| l.push(msg(ChatRole::Assistant, "the parser again")));
        assert_eq!(find.matches.get_untracked(), [0, 1, 3]);
        assert_eq!(find.mark(0), (true, true));
        // A new query starts again at the newest match.
        find.query.set("thanks".into());
        assert_eq!(find.mark(2), (true, true));
        // Opening on a History search's words.
        find.close();
        find.open_on("fixed");
        assert_eq!(find.matches.get_untracked(), [1]);
        assert!(is_find_shortcut(
            &Key::Character("f".into()),
            Modifiers::CONTROL
        ));
        assert!(is_find_shortcut(
            &Key::Character("F".into()),
            Modifiers::META
        ));
        assert!(!is_find_shortcut(
            &Key::Character("f".into()),
            Modifiers::CONTROL | Modifiers::SHIFT
        ));
        assert!(!is_find_shortcut(
            &Key::Character("f".into()),
            Modifiers::empty()
        ));
    }
}
