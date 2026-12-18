//! Terminal behaviour, tested through the real code: the screen model
//! (`terminal_emu::TermCore`, its 256-colour palette and OSC 7 parsing), the
//! output cleaner the agent's shell tool uses (`phazeai_core::text`), and the
//! tab-rename rule of the terminal panel.
//!
//! Every test calls production functions; nothing here re-implements them.
//! The screen model's own unit tests (`panels/terminal_emu_tests.rs`) cover
//! cursor movement, blocks, selection and real PTYs in more depth.
//!
//! Run: `cargo test -p phazeai-ui --test terminal_tests`

use phazeai_core::constants::terminal::{SCROLLBACK_DRAIN, SCROLLBACK_LIMIT};
use phazeai_core::text::clean_terminal_output;
use phazeai_ui::panels::terminal::tab_rename;
use phazeai_ui::panels::terminal_emu::{parse_osc7, TermCore, TermPalette, ANSI_BASE};

fn clean(s: &str) -> String {
    clean_terminal_output(s).into_owned()
}

fn rgb(palette: &TermPalette, idx: u8) -> (u8, u8, u8) {
    let c = palette.indexed(idx);
    (c.r, c.g, c.b)
}

fn numbered_lines(count: usize) -> Vec<u8> {
    let mut v = Vec::new();
    for i in 0..count {
        v.extend_from_slice(format!("line {i}\r\n").as_bytes());
    }
    v
}

// ── Output cleaning (shell tool output sent to the model) ────────────────────

#[test]
fn ansi_colours_are_removed() {
    assert_eq!(clean("\x1b[32mgreen\x1b[0m text"), "green text");
}

#[test]
fn plain_text_passes_through_unchanged() {
    let text = "hello world\nsecond line";
    assert!(matches!(
        clean_terminal_output(text),
        std::borrow::Cow::Borrowed(_)
    ));
    assert_eq!(clean(text), text);
}

#[test]
fn empty_output_stays_empty() {
    assert_eq!(clean(""), "");
}

#[test]
fn bold_and_reset_are_removed() {
    assert_eq!(
        clean("\x1b[1mbold\x1b[22m and \x1b[0mplain"),
        "bold and plain"
    );
}

#[test]
fn indexed_256_colour_is_removed() {
    assert_eq!(clean("\x1b[38;5;196mred\x1b[0m"), "red");
}

#[test]
fn true_colour_is_removed() {
    assert_eq!(clean("\x1b[38;2;255;128;0morange\x1b[0m"), "orange");
}

#[test]
fn window_title_is_removed() {
    assert_eq!(clean("\x1b]0;my title\x07after"), "after");
}

#[test]
fn hyperlink_markup_is_removed_and_its_text_kept() {
    assert_eq!(
        clean("\x1b]8;;https://example.com\x1b\\link\x1b]8;;\x1b\\ done"),
        "link done"
    );
}

#[test]
fn charset_switch_is_removed_whole() {
    // `ESC ( B` is three bytes; the `B` is not text.
    assert_eq!(clean("\x1b(Bok"), "ok");
}

#[test]
fn newlines_are_kept() {
    assert_eq!(clean("\x1b[31ma\x1b[0m\nb\n"), "a\nb\n");
}

#[test]
fn cursor_moves_alone_leave_nothing() {
    assert_eq!(clean("\x1b[2J\x1b[H\x1b[?25l"), "");
}

#[test]
fn carriage_return_redraw_keeps_the_last_drawing() {
    // A progress bar redrawn in place reads as its final state.
    assert_eq!(clean("10%\r50%\r100%\n"), "100%\n");
}

// ── OSC 7: the shell reports its working directory ───────────────────────────

#[test]
fn osc7_triple_slash_has_no_host() {
    assert_eq!(
        parse_osc7("file:///home/user/project"),
        Some("/home/user/project".into())
    );
}

#[test]
fn osc7_host_is_dropped() {
    assert_eq!(
        parse_osc7("file://myhost/home/user/project"),
        Some("/home/user/project".into())
    );
}

#[test]
fn osc7_root_directory() {
    assert_eq!(parse_osc7("file:///"), Some("/".into()));
}

#[test]
fn osc7_percent_escapes_are_decoded() {
    assert_eq!(
        parse_osc7("file:///home/user/My%20Project"),
        Some("/home/user/My Project".into())
    );
}

#[test]
fn osc7_other_schemes_are_refused() {
    assert_eq!(parse_osc7("https://example.com/x"), None);
    assert_eq!(parse_osc7(""), None);
}

#[test]
fn osc7_without_a_path_is_refused() {
    assert_eq!(parse_osc7("file://"), None);
    assert_eq!(parse_osc7("file://hostonly"), None);
}

#[test]
fn osc7_from_the_shell_moves_the_terminal_cwd() {
    let mut core = TermCore::new(40, 5);
    let out = core.feed(b"\x1b]7;file:///tmp/work%20dir\x07");
    assert!(out.cwd_changed);
    assert_eq!(core.cwd(), Some("/tmp/work dir"));
}

// ── Tab rename ───────────────────────────────────────────────────────────────

#[test]
fn rename_keeps_a_plain_name() {
    assert_eq!(tab_rename("build"), Some("build".into()));
}

#[test]
fn rename_trims_surrounding_whitespace() {
    assert_eq!(tab_rename("  server  "), Some("server".into()));
}

#[test]
fn rename_to_nothing_keeps_the_old_name() {
    assert_eq!(tab_rename(""), None);
    assert_eq!(tab_rename("   \t "), None);
}

#[test]
fn rename_keeps_long_names_whole() {
    let long = "a-very-long-terminal-name-for-the-dev-server";
    assert_eq!(tab_rename(long), Some(long.into()));
}

// ── 256-colour palette ───────────────────────────────────────────────────────

#[test]
fn colours_0_to_15_are_the_ansi_base() {
    let p = TermPalette::default();
    for (i, base) in ANSI_BASE.iter().enumerate() {
        assert_eq!(rgb(&p, i as u8), (base.r, base.g, base.b), "index {i}");
    }
    assert_eq!(rgb(&p, 0), (0, 0, 0), "black");
}

#[test]
fn colour_cube_corners() {
    let p = TermPalette::default();
    assert_eq!(rgb(&p, 16), (0, 0, 0), "cube start");
    assert_eq!(rgb(&p, 196), (255, 0, 0), "pure red");
    assert_eq!(rgb(&p, 46), (0, 255, 0), "pure green");
    assert_eq!(rgb(&p, 21), (0, 0, 255), "pure blue");
    assert_eq!(rgb(&p, 231), (255, 255, 255), "cube end");
}

#[test]
fn colour_cube_steps() {
    let p = TermPalette::default();
    // 16 + 36r + 6g + b, each level 0 or 55 + 40v.
    assert_eq!(rgb(&p, 16 + 36 + 12 + 3), (95, 135, 175));
}

#[test]
fn grayscale_ramp() {
    let p = TermPalette::default();
    assert_eq!(rgb(&p, 232), (8, 8, 8));
    assert_eq!(rgb(&p, 255), (238, 238, 238));
    for idx in 232..=255u8 {
        let (r, g, b) = rgb(&p, idx);
        assert!(r == g && g == b, "index {idx} is not neutral: {r},{g},{b}");
    }
}

#[test]
fn a_theme_palette_changes_only_colours_0_to_15() {
    let mut p = TermPalette::default();
    p.ansi[1].r = 1;
    assert_eq!(rgb(&p, 1).0, 1);
    assert_eq!(rgb(&p, 196), (255, 0, 0));
}

// ── Scrollback ───────────────────────────────────────────────────────────────

#[test]
fn scrollback_under_the_limit_is_kept_whole() {
    let mut core = TermCore::new(30, 5);
    core.feed(&numbered_lines(500));
    assert_eq!(core.trimmed_rows(), 0);
    assert!(core.history_size() >= 495);
}

#[test]
fn scrollback_is_not_trimmed_until_the_drain_margin_is_passed() {
    // Trimming waits for LIMIT + DRAIN rows, so a little over the limit stays.
    let mut core = TermCore::new(30, 5);
    core.feed(&numbered_lines(SCROLLBACK_LIMIT + SCROLLBACK_DRAIN / 2));
    assert_eq!(core.trimmed_rows(), 0);
    assert!(core.history_size() > SCROLLBACK_LIMIT);
}

#[test]
fn scrollback_past_the_margin_is_cut_back_to_the_limit() {
    let mut core = TermCore::new(30, 5);
    core.feed(&numbered_lines(SCROLLBACK_LIMIT + SCROLLBACK_DRAIN + 100));
    assert!(core.trimmed_rows() > 0);
    assert!(core.history_size() <= SCROLLBACK_LIMIT + SCROLLBACK_DRAIN);
    // The oldest lines went; the newest are on screen.
    let text = core.all_text();
    assert!(!text.contains("line 0\n"), "oldest line still kept");
    let last = format!("line {}", SCROLLBACK_LIMIT + SCROLLBACK_DRAIN + 99);
    assert!(core.screen_lines_text().contains(&last));
}

#[test]
fn prompts_keep_their_rows_across_a_trim() {
    let mut core = TermCore::new(30, 5);
    core.feed(b"\x1b]133;A\x07$ old\r\n");
    core.feed(&numbered_lines(SCROLLBACK_LIMIT + SCROLLBACK_DRAIN + 50));
    core.feed(b"\x1b]133;D;0\x07\x1b]133;A\x07$ new\r\n");
    // Scroll the new prompt off the screen so jumping back has to find it.
    core.feed(&numbered_lines(30));
    let rows = core.prompt_rows();
    // The old prompt's row was trimmed away; the new one is still exact.
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(rows[0] >= core.trimmed_rows());
    assert!(core.jump_prompt(-1));
    assert_eq!(core.screen_lines_text()[0], "$ new");
}

// ── Screen text ──────────────────────────────────────────────────────────────

#[test]
fn styled_runs_read_as_one_line_of_text() {
    let mut core = TermCore::new(40, 3);
    core.feed(b"\x1b[32mHello\x1b[0m, \x1b[1;31mworld\x1b[0m");
    assert_eq!(core.screen_lines_text()[0], "Hello, world");
}

#[test]
fn an_untouched_row_reads_empty() {
    let mut core = TermCore::new(40, 3);
    core.feed(b"only the first row");
    let rows = core.screen_lines_text();
    assert_eq!(rows[0], "only the first row");
    assert_eq!(rows[1], "");
    assert_eq!(rows[2], "");
}

#[test]
fn trailing_spaces_are_not_part_of_a_row() {
    let mut core = TermCore::new(40, 2);
    core.feed(b"text   ");
    assert_eq!(core.screen_lines_text()[0], "text");
}
