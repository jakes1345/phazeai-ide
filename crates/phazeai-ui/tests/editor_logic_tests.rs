//! Editor behaviour in the UI crate, tested through the functions the editor
//! itself calls: the word under the cursor (Ctrl+D and the word highlight),
//! vim normal-mode keys, the find bar and its Replace / Replace All, and
//! Replace All in the Search panel.
//!
//! Run: `cargo test -p phazeai-ui --test editor_logic_tests`

use phazeai_ui::app::{vim_normal_key, VimKeyOutcome, VimMotion, VimNormalState};
use phazeai_ui::panels::editor::{word_at_line_col, word_at_offset};
use phazeai_ui::panels::find_text::{
    find_matches, replace_all, replacement_for, unescape, FindOptions,
};
use phazeai_ui::panels::search::{replace_in_text, ReplaceOptions};

// ── Word under the cursor ────────────────────────────────────────────────────

fn word(text: &str, offset: usize) -> Option<String> {
    word_at_offset(text, offset).map(|(_, _, w)| w)
}

#[test]
fn word_at_offset_finds_the_identifier_and_its_range() {
    let text = "let my_value = 42;";
    let at = text.find("value").unwrap();
    assert_eq!(word_at_offset(text, at), Some((4, 12, "my_value".into())));
}

#[test]
fn word_at_offset_at_the_first_and_last_character() {
    let text = "hello world";
    assert_eq!(word(text, 0).as_deref(), Some("hello"));
    assert_eq!(word(text, 4).as_deref(), Some("hello"));
    assert_eq!(word(text, 6).as_deref(), Some("world"));
}

#[test]
fn word_at_offset_on_punctuation_or_space_is_none() {
    let text = "a + b";
    assert_eq!(word(text, 1), None);
    assert_eq!(word(text, 2), None);
}

#[test]
fn word_at_offset_past_the_end_is_none() {
    assert_eq!(word("abc", 10), None);
}

#[test]
fn word_at_offset_counts_non_ascii_letters_as_word() {
    let text = "let größe = 1;";
    let at = text.find('ö').unwrap();
    assert_eq!(word(text, at).as_deref(), Some("größe"));
}

#[test]
fn word_highlight_takes_the_word_just_before_the_cursor_at_line_end() {
    // The highlight's version keeps the word when the cursor sits after it.
    assert_eq!(word_at_line_col("hello", 5).as_deref(), Some("hello"));
    assert_eq!(word_at_line_col("foo bar", 1).as_deref(), Some("foo"));
    assert_eq!(word_at_line_col("", 0), None);
}

// ── Vim normal mode ──────────────────────────────────────────────────────────

fn key(k: &str) -> VimKeyOutcome {
    vim_normal_key(VimNormalState::default(), k)
}

fn after(first: &str, second: &str) -> VimKeyOutcome {
    let waiting = key(first);
    assert_eq!(waiting.motion, None, "{first} alone does nothing yet");
    vim_normal_key(
        VimNormalState {
            pending: waiting.pending,
            ..Default::default()
        },
        second,
    )
}

#[test]
fn vim_movement_keys() {
    let cases = [
        ("h", VimMotion::Left),
        ("j", VimMotion::Down),
        ("k", VimMotion::Up),
        ("l", VimMotion::Right),
        ("w", VimMotion::WordForward),
        ("b", VimMotion::WordBackward),
        ("0", VimMotion::LineStart),
        ("$", VimMotion::LineEnd),
        ("G", VimMotion::GotoFileBottom),
        ("%", VimMotion::JumpMatchingBracket),
    ];
    for (k, motion) in cases {
        let out = key(k);
        assert_eq!(out.motion, Some(motion), "{k}");
        assert!(!out.leave_normal, "{k} stays in normal mode");
        assert_eq!(out.repeatable, None, "{k} is not a change");
    }
}

#[test]
fn vim_keys_that_enter_insert_mode() {
    let cases = [
        ("i", VimMotion::EnterInsert),
        ("a", VimMotion::EnterInsertAfter),
        ("o", VimMotion::EnterInsertNewlineBelow),
        ("A", VimMotion::InsertAtLineEnd),
        ("I", VimMotion::InsertAtLineStart),
        ("C", VimMotion::ChangeToLineEnd),
    ];
    for (k, motion) in cases {
        let out = key(k);
        assert_eq!(out.motion, Some(motion), "{k}");
        assert!(out.leave_normal, "{k} enters insert mode");
    }
}

#[test]
fn vim_single_key_edits() {
    assert_eq!(key("x").motion, Some(VimMotion::DeleteChar));
    assert_eq!(key("p").motion, Some(VimMotion::Paste));
    assert_eq!(key("P").motion, Some(VimMotion::PasteBefore));
    let d = key("D");
    assert_eq!(d.motion, Some(VimMotion::DeleteToLineEnd));
    assert_eq!(
        d.repeatable,
        Some(VimMotion::DeleteToLineEnd),
        "D can be repeated with ."
    );
}

#[test]
fn vim_two_key_commands() {
    assert_eq!(after("g", "g").motion, Some(VimMotion::GotoFileTop));
    assert_eq!(after("y", "y").motion, Some(VimMotion::YankLine));
    let dd = after("d", "d");
    assert_eq!(dd.motion, Some(VimMotion::DeleteLine));
    assert_eq!(dd.repeatable, Some(VimMotion::DeleteLine));
    let cc = after("c", "c");
    assert_eq!(cc.motion, Some(VimMotion::ChangeWholeLine));
    assert!(cc.leave_normal);
    let cw = after("c", "w");
    assert_eq!(cw.motion, Some(VimMotion::ChangeWord));
    assert!(cw.leave_normal);
}

#[test]
fn vim_keys_that_take_a_character() {
    let r = after("r", "z");
    assert_eq!(r.motion, Some(VimMotion::ReplaceChar('z')));
    assert_eq!(r.repeatable, Some(VimMotion::ReplaceChar('z')));
    assert_eq!(after("m", "a").motion, Some(VimMotion::SetMark('a')));
    assert_eq!(after("`", "a").motion, Some(VimMotion::GotoMark('a')));
}

#[test]
fn vim_first_keys_wait_for_a_second() {
    for k in ["d", "g", "y", "c", "r", "m", "`"] {
        let out = key(k);
        assert_eq!(out.pending, k.chars().next(), "{k}");
        assert_eq!(out.motion, None);
    }
}

#[test]
fn vim_an_unbound_pair_does_nothing_and_clears_the_wait() {
    // `dw` is not bound: both keys are used up and nothing happens.
    let out = after("d", "w");
    assert_eq!(out, VimKeyOutcome::default());
    let out = after("g", "x");
    assert_eq!(out.pending, None);
    assert_eq!(out.motion, None);
}

#[test]
fn vim_dot_repeats_the_last_change() {
    let state = VimNormalState {
        last: Some(VimMotion::DeleteLine),
        ..Default::default()
    };
    assert_eq!(
        vim_normal_key(state, ".").motion,
        Some(VimMotion::DeleteLine)
    );
    assert_eq!(key(".").motion, None, "nothing to repeat yet");
}

#[test]
fn vim_visual_mode_keys() {
    let v = key("v");
    assert_eq!(v.visual, Some(true));
    assert_eq!(v.visual_line, Some(false));
    assert_eq!(v.motion, Some(VimMotion::VisualCharStart));
    let line = key("V");
    assert_eq!(line.visual_line, Some(true));
    assert_eq!(line.motion, Some(VimMotion::VisualLineStart));

    let visual = VimNormalState {
        visual: true,
        ..Default::default()
    };
    for k in ["d", "x"] {
        let out = vim_normal_key(visual, k);
        assert_eq!(out.motion, Some(VimMotion::DeleteVisualSelection), "{k}");
        assert_eq!(out.visual, Some(false));
    }
    let y = vim_normal_key(visual, "y");
    assert_eq!(y.motion, Some(VimMotion::YankVisualSelection));
    assert_eq!(y.visual, Some(false));
    let c = vim_normal_key(visual, "c");
    assert_eq!(c.motion, Some(VimMotion::ChangeVisualSelection));
    assert!(c.leave_normal);
    // Movement keys still move (and grow) the selection.
    assert_eq!(vim_normal_key(visual, "j").motion, Some(VimMotion::Down));
    assert_eq!(vim_normal_key(visual, "j").visual, None);
}

#[test]
fn vim_colon_opens_the_command_bar() {
    let out = key(":");
    assert!(out.open_ex);
    assert_eq!(out.motion, None);
}

#[test]
fn vim_unbound_keys_do_nothing() {
    for k in ["q", "z", "~", "Q"] {
        assert_eq!(key(k), VimKeyOutcome::default(), "{k}");
    }
}

// ── Find bar ─────────────────────────────────────────────────────────────────

const ANY_CASE: FindOptions = FindOptions {
    case_sensitive: false,
    regex: false,
    whole_word: false,
};
const EXACT_CASE: FindOptions = FindOptions {
    case_sensitive: true,
    regex: false,
    whole_word: false,
};
const REGEX: FindOptions = FindOptions {
    case_sensitive: true,
    regex: true,
    whole_word: false,
};

#[test]
fn find_empty_query_finds_nothing() {
    assert!(find_matches("abc", "", ANY_CASE).is_empty());
}

#[test]
fn find_every_occurrence_in_order() {
    let text = "foo bar foo baz foo";
    assert_eq!(
        find_matches(text, "foo", EXACT_CASE),
        vec![(0, 3), (8, 11), (16, 19)]
    );
}

#[test]
fn find_ignores_case_by_default() {
    let text = "Foo FOO foo";
    assert_eq!(find_matches(text, "foo", ANY_CASE).len(), 3);
    assert_eq!(find_matches(text, "foo", EXACT_CASE), vec![(8, 11)]);
}

#[test]
fn find_without_case_keeps_offsets_right_after_wide_characters() {
    // Lowercasing "İ" makes it longer; offsets must still point into the text.
    let text = "İstanbul foo";
    let hits = find_matches(text, "FOO", ANY_CASE);
    assert_eq!(hits, vec![(text.find("foo").unwrap(), text.len())]);
    assert_eq!(&text[hits[0].0..hits[0].1], "foo");
}

#[test]
fn find_literal_treats_regex_characters_as_text() {
    assert_eq!(find_matches("a.b axb", "a.b", EXACT_CASE), vec![(0, 3)]);
    assert_eq!(find_matches("call(x)", "(x)", EXACT_CASE), vec![(4, 7)]);
}

#[test]
fn find_matches_do_not_overlap() {
    assert_eq!(find_matches("aaaa", "aa", EXACT_CASE), vec![(0, 2), (2, 4)]);
}

#[test]
fn find_escaped_newline_matches_across_lines() {
    let text = "end\nstart";
    assert_eq!(find_matches(text, "end\\nstart", EXACT_CASE), vec![(0, 9)]);
}

#[test]
fn find_whole_word_skips_matches_inside_words() {
    let opts = FindOptions {
        whole_word: true,
        ..EXACT_CASE
    };
    let text = "cat concat cat_x cat.";
    assert_eq!(find_matches(text, "cat", opts), vec![(0, 3), (17, 20)]);
}

#[test]
fn find_regex() {
    let text = "fn alpha() {}\nfn beta() {}";
    let hits = find_matches(text, r"fn \w+", REGEX);
    let found: Vec<&str> = hits.iter().map(|&(s, e)| &text[s..e]).collect();
    assert_eq!(found, vec!["fn alpha", "fn beta"]);
}

#[test]
fn find_regex_ignores_case_unless_asked() {
    let opts = FindOptions {
        case_sensitive: false,
        ..REGEX
    };
    assert_eq!(find_matches("Hello hello", "^hello", opts), vec![(0, 5)]);
    assert!(find_matches("Hello", "^hello", REGEX).is_empty());
}

#[test]
fn find_invalid_regex_or_empty_matches_find_nothing() {
    assert!(find_matches("abc", "(unclosed", REGEX).is_empty());
    assert!(
        find_matches("abc", "x*", REGEX).is_empty(),
        "only empty matches"
    );
}

// ── Replace ──────────────────────────────────────────────────────────────────

#[test]
fn replace_all_literal() {
    assert_eq!(
        replace_all("foo bar foo", "foo", "qux", EXACT_CASE),
        "qux bar qux"
    );
    assert_eq!(replace_all("foo bar", "zzz", "qux", EXACT_CASE), "foo bar");
    assert_eq!(replace_all("a, b, c", ", ", "", EXACT_CASE), "abc");
}

#[test]
fn replace_all_without_case_replaces_every_case() {
    assert_eq!(replace_all("Foo foo FOO", "foo", "x", ANY_CASE), "x x x");
    assert_eq!(
        replace_all("Foo foo FOO", "foo", "x", EXACT_CASE),
        "Foo x FOO"
    );
}

#[test]
fn replace_literal_keeps_dollar_signs() {
    assert_eq!(replace_all("price", "price", "$5", EXACT_CASE), "$5");
}

#[test]
fn replace_escaped_newline_and_tab() {
    assert_eq!(unescape("a\\nb\\tc"), "a\nb\tc");
    assert_eq!(replace_all("a;b", ";", "\\n", EXACT_CASE), "a\nb");
}

#[test]
fn replace_regex_expands_groups() {
    assert_eq!(
        replace_all("2024-01-15", r"(\d+)-(\d+)-(\d+)", "$3/$2/$1", REGEX),
        "15/01/2024"
    );
    assert_eq!(
        replace_all("key=value", r"(?P<k>\w+)=(?P<v>\w+)", "${v}=${k}", REGEX),
        "value=key"
    );
    assert_eq!(replace_all("a1 b2", r"\d", "<$0>", REGEX), "a<1> b<2>");
}

#[test]
fn replace_one_match_uses_its_own_groups() {
    let text = "x=1 y=2";
    let hits = find_matches(text, r"(\w)=(\d)", REGEX);
    let (s, e) = hits[1];
    assert_eq!(
        replacement_for(text, s, e, r"(\w)=(\d)", "$2=$1", REGEX),
        "2=y"
    );
}

// ── Search panel: Replace All in files ───────────────────────────────────────

#[test]
fn files_replace_literal_counts_and_replaces() {
    let opts = ReplaceOptions {
        case_sensitive: true,
        ..Default::default()
    };
    assert_eq!(
        replace_in_text("foo foo bar", "foo", "baz", opts),
        ("baz baz bar".into(), 2)
    );
}

#[test]
fn files_replace_without_case_keeps_a_literal_dollar() {
    // Before, a case-insensitive literal replace read `$1` as a group.
    let opts = ReplaceOptions::default();
    assert_eq!(
        replace_in_text("Cost: PRICE", "price", "$1.00", opts),
        ("Cost: $1.00".into(), 1)
    );
}

#[test]
fn files_replace_whole_word_matches_what_the_search_found() {
    // The search runs with --word-regexp; Replace All must not touch
    // "concat" when only whole words were listed.
    let opts = ReplaceOptions {
        whole_word: true,
        case_sensitive: true,
        ..Default::default()
    };
    assert_eq!(
        replace_in_text("cat concat cat", "cat", "dog", opts),
        ("dog concat dog".into(), 2)
    );
}

#[test]
fn files_replace_regex_expands_groups() {
    let opts = ReplaceOptions {
        regex: true,
        case_sensitive: true,
        ..Default::default()
    };
    assert_eq!(
        replace_in_text("let a = b;", r"(\w) = (\w)", "$2 = $1", opts),
        ("let b = a;".into(), 1)
    );
}

#[test]
fn files_replace_with_an_invalid_regex_changes_nothing() {
    let opts = ReplaceOptions {
        regex: true,
        ..Default::default()
    };
    assert_eq!(replace_in_text("abc", "(", "x", opts), ("abc".into(), 0));
}
