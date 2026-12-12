//! The rows of a file-change review, shared by the chat panel and Composer:
//! each hunk under a header (where its Keep/Undo button goes), unchanged
//! runs folded, and a plain-text form for a list of changed files.

/// One row of the file-change review.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum DiffViewRow {
    /// The header above a hunk, with its keep/undo button.
    Header { hunk: usize, total: usize },
    /// A line: `' '` unchanged (or `'⋯'` for folded unchanged lines), `'-'`
    /// removed, `'+'` added; `hunk` is the hunk it belongs to.
    Line {
        n: usize,
        tag: char,
        text: String,
        hunk: Option<usize>,
    },
}

impl DiffViewRow {
    pub(crate) fn key(&self) -> String {
        match self {
            Self::Header { hunk, total } => format!("h{hunk}/{total}"),
            Self::Line { n, tag, text, .. } => format!("{n}{tag}{text}"),
        }
    }
}

/// Unchanged lines shown on each side of a hunk; longer runs fold.
pub(crate) const DIFF_CONTEXT: usize = 3;

/// The rows of the review for a change from `before` to `after`.
pub(crate) fn diff_view_rows(before: &str, after: &str) -> Vec<DiffViewRow> {
    use phazeai_core::review::Row;
    let rows = phazeai_core::review::rows(before, after);
    let total = rows
        .iter()
        .filter(|r| matches!(r, Row::Hunk { .. }))
        .count();
    let mut out = Vec::new();
    let mut n = 0;
    let mut line = |out: &mut Vec<DiffViewRow>, tag: char, text: String, hunk: Option<usize>| {
        n += 1;
        out.push(DiffViewRow::Line { n, tag, text, hunk });
    };
    let mut i = 0;
    while i < rows.len() {
        match &rows[i] {
            Row::Hunk {
                index,
                removed,
                added,
            } => {
                out.push(DiffViewRow::Header {
                    hunk: *index,
                    total,
                });
                for l in removed {
                    line(&mut out, '-', l.clone(), Some(*index));
                }
                for l in added {
                    line(&mut out, '+', l.clone(), Some(*index));
                }
                i += 1;
            }
            Row::Same(_) => {
                let start = i;
                while i < rows.len() && matches!(rows[i], Row::Same(_)) {
                    i += 1;
                }
                let run: Vec<&str> = rows[start..i]
                    .iter()
                    .map(|r| match r {
                        Row::Same(t) => t.as_str(),
                        Row::Hunk { .. } => "",
                    })
                    .collect();
                // Context after the hunk above and before the hunk below.
                let head = if start == 0 { 0 } else { DIFF_CONTEXT };
                let tail = if i == rows.len() { 0 } else { DIFF_CONTEXT };
                if run.len() <= head + tail + 1 {
                    for t in run {
                        line(&mut out, ' ', t.to_string(), None);
                    }
                } else {
                    for t in &run[..head] {
                        line(&mut out, ' ', t.to_string(), None);
                    }
                    let folded = run.len() - head - tail;
                    line(&mut out, '⋯', format!("{folded} unchanged lines"), None);
                    for t in &run[run.len() - tail..] {
                        line(&mut out, ' ', t.to_string(), None);
                    }
                }
            }
        }
    }
    out
}

/// The most lines [`change_text`] shows for one file.
pub(crate) const CHANGE_TEXT_LINES: usize = 400;

/// A change as plain text for a list of changed files: `- ` removed, `+ `
/// added, `  ` context, `⋯ ` folded lines; a new file is all `+` lines and a
/// deleted one all `-` lines (`None` on that side: no file). Text that is not
/// UTF-8 is described, not shown. At most [`CHANGE_TEXT_LINES`] lines, with a
/// note when cut.
pub(crate) fn change_text(before: Option<&[u8]>, after: Option<&[u8]>) -> String {
    let (Ok(before), Ok(after)) = (
        before.map(std::str::from_utf8).transpose(),
        after.map(std::str::from_utf8).transpose(),
    ) else {
        return "(binary file changed)".to_string();
    };
    let rows = diff_view_rows(before.unwrap_or(""), after.unwrap_or(""));
    let mut lines: Vec<String> = rows
        .into_iter()
        .filter_map(|row| match row {
            DiffViewRow::Header { .. } => None,
            DiffViewRow::Line { tag, text, .. } => {
                Some(format!("{tag} {}", text.trim_end_matches(['\n', '\r'])))
            }
        })
        .collect();
    match (before, after) {
        (None, Some(_)) => lines.insert(0, "(new file)".to_string()),
        (Some(_), None) => lines.insert(0, "(deleted)".to_string()),
        _ => {}
    }
    if lines.len() > CHANGE_TEXT_LINES {
        let more = lines.len() - CHANGE_TEXT_LINES;
        lines.truncate(CHANGE_TEXT_LINES);
        lines.push(format!("… {more} more lines"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn change_text_marks_new_deleted_and_binary_files_and_cuts_long_ones() {
        assert_eq!(
            change_text(Some(b"a\nb\n"), Some(b"a\nc\n")),
            "  a\n- b\n+ c"
        );
        assert_eq!(change_text(None, Some(b"x\ny\n")), "(new file)\n+ x\n+ y");
        assert_eq!(change_text(Some(b"x\n"), None), "(deleted)\n- x");
        assert_eq!(
            change_text(Some(&[0xff, 0x00]), Some(b"x")),
            "(binary file changed)"
        );
        let big: String = (0..1000).map(|n| format!("{n}\n")).collect();
        let text = change_text(None, Some(big.as_bytes()));
        assert_eq!(text.lines().count(), CHANGE_TEXT_LINES + 1);
        assert!(
            text.ends_with("… 601 more lines"),
            "{}",
            text.lines().last().unwrap()
        );
    }
}
