//! Next-edit prediction: after the developer changes something, the change
//! they will most likely make next, somewhere else in the file, offered so
//! that one key makes it.
//!
//! Two predictors, cheapest first:
//!
//! * [`follow_rename`] needs no model. When the latest edit turned one name
//!   into another (`count` into `total`), the next place the old name is still
//!   used is the next edit. It costs nothing and answers at once.
//! * [`predict_with`] asks the provider's small model, showing it the recent
//!   edits and the code around the cursor. It answers with the lines to
//!   change and what they become, which must match the file exactly or the
//!   answer is dropped ([`parse`]).
//!
//! The editor feeds [`EditHistory`] the file's text at each typing pause; a
//! [`Prediction`] is checked against the text again before it is applied.

use std::collections::VecDeque;
use std::path::Path;

use crate::config::Settings;
use crate::llm::{LlmClient, Message};
use crate::privacy::PrivacyPolicy;

/// Edits kept for the model to see.
const HISTORY: usize = 6;
/// The most text of one edit's side the model is shown.
const EDIT_CHARS: usize = 600;
/// Lines of code around the cursor the model is shown, each way.
const WINDOW_LINES: usize = 30;
/// The most lines a predicted change may replace or write.
const MAX_LINES: usize = 12;
/// The marker the model sees at the cursor.
const CURSOR: &str = "<|cursor|>";

/// One change to a file: `old` at byte `offset` became `new`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edit {
    pub offset: usize,
    pub old: String,
    pub new: String,
}

impl Edit {
    /// The single change that turns `before` into `after`, found by trimming
    /// what they share at each end. `None` when they are the same.
    pub fn between(before: &str, after: &str) -> Option<Edit> {
        if before == after {
            return None;
        }
        let mut start = before
            .bytes()
            .zip(after.bytes())
            .take_while(|(a, b)| a == b)
            .count();
        while !before.is_char_boundary(start) || !after.is_char_boundary(start) {
            start -= 1;
        }
        let max_tail = before.len().min(after.len()) - start;
        let mut tail = before
            .bytes()
            .rev()
            .zip(after.bytes().rev())
            .take(max_tail)
            .take_while(|(a, b)| a == b)
            .count();
        while !before.is_char_boundary(before.len() - tail)
            || !after.is_char_boundary(after.len() - tail)
        {
            tail -= 1;
        }
        Some(Edit {
            offset: start,
            old: before[start..before.len() - tail].to_string(),
            new: after[start..after.len() - tail].to_string(),
        })
    }
}

/// The recent edits to one file, oldest first, as the editor saw them at
/// each typing pause. Typing that continues an edit (more letters of the
/// same word) extends it rather than adding another.
#[derive(Debug, Default)]
pub struct EditHistory {
    edits: VecDeque<Edit>,
    /// The text at the last pause.
    last: Option<String>,
    /// The text before the latest edit, to rebuild it when it is extended.
    base: Option<String>,
}

impl EditHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// The file's text now. The first call only records it.
    pub fn observe(&mut self, text: &str) {
        let Some(last) = self.last.replace(text.to_string()) else {
            return;
        };
        let Some(edit) = Edit::between(&last, text) else {
            return;
        };
        if let (Some(prev), Some(base)) = (self.edits.back(), &self.base) {
            // The new edit touches what the latest one wrote, with nothing but
            // word characters between: the same edit, still going.
            let span = prev.offset..prev.offset + prev.new.len();
            let (from, to) = (edit.offset, edit.offset + edit.old.len());
            let gap = if to < span.start {
                last.get(to..span.start)
            } else if from > span.end {
                last.get(span.end..from)
            } else {
                Some("")
            };
            if gap.is_some_and(|g| g.chars().all(is_word)) {
                match Edit::between(base, text) {
                    Some(combined) => *self.edits.back_mut().expect("checked above") = combined,
                    None => {
                        self.edits.pop_back();
                        self.base = None;
                    }
                }
                return;
            }
        }
        self.base = Some(last);
        self.edits.push_back(edit);
        while self.edits.len() > HISTORY {
            self.edits.pop_front();
        }
    }

    /// The edits, oldest first.
    pub fn edits(&self) -> impl Iterator<Item = &Edit> {
        self.edits.iter()
    }

    /// The latest edit, if any.
    pub fn latest(&self) -> Option<&Edit> {
        self.edits.back()
    }
}

/// A predicted next edit: `old` at byte `offset` of the current text becomes
/// `new`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prediction {
    pub offset: usize,
    pub old: String,
    pub new: String,
}

impl Prediction {
    /// Whether the prediction still fits `text`: `old` is where it was.
    pub fn applies_to(&self, text: &str) -> bool {
        text.get(self.offset..self.offset + self.old.len()) == Some(self.old.as_str())
    }

    /// The 0-based line it starts on, in `text`.
    pub fn line_in(&self, text: &str) -> usize {
        text[..self.offset.min(text.len())].matches('\n').count()
    }

    /// `text` with the prediction made, or `None` if it no longer fits.
    pub fn apply(&self, text: &str) -> Option<String> {
        self.applies_to(text).then(|| {
            let mut out = String::with_capacity(text.len() + self.new.len());
            out.push_str(&text[..self.offset]);
            out.push_str(&self.new);
            out.push_str(&text[self.offset + self.old.len()..]);
            out
        })
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The whole word of `text` that covers `start..end` (grown to word ends),
/// and where it starts. `None` if the span holds anything but word characters.
fn word_around(text: &str, start: usize, end: usize) -> Option<(usize, &str)> {
    if !text[start..end].chars().all(is_word) {
        return None;
    }
    let from = text[..start]
        .char_indices()
        .rev()
        .take_while(|(_, c)| is_word(*c))
        .last()
        .map_or(start, |(i, _)| i);
    let to = text[end..]
        .char_indices()
        .find(|(_, c)| !is_word(*c))
        .map_or(text.len(), |(i, _)| end + i);
    (from < to).then(|| (from, &text[from..to]))
}

/// Every place `word` stands as a whole word in `text`.
fn whole_word_matches<'a>(text: &'a str, word: &'a str) -> impl Iterator<Item = usize> + 'a {
    text.match_indices(word).map(|(i, _)| i).filter(move |&i| {
        let before = text[..i].chars().next_back();
        let after = text[i + word.len()..].chars().next();
        !before.is_some_and(is_word) && !after.is_some_and(is_word)
    })
}

/// When the latest edit renamed a word, the next place the old word is still
/// used: after the cursor first, then from the top. `text` is the file now
/// (after `latest`).
pub fn follow_rename(text: &str, cursor: usize, latest: &Edit) -> Option<Prediction> {
    let end_now = latest.offset + latest.new.len();
    if end_now > text.len() || !text.is_char_boundary(latest.offset) {
        return None;
    }
    let (new_start, new_word) = word_around(text, latest.offset, end_now)?;
    // The text as it was before the edit, around the same spot.
    let mut before = String::with_capacity(text.len());
    before.push_str(&text[..latest.offset]);
    before.push_str(&latest.old);
    before.push_str(&text[end_now..]);
    let (_, old_word) = word_around(&before, latest.offset, latest.offset + latest.old.len())?;
    if old_word == new_word
        || old_word.chars().count() < 2
        || new_word.is_empty()
        || old_word.starts_with(|c: char| c.is_ascii_digit())
    {
        return None;
    }
    let spots: Vec<usize> = whole_word_matches(text, old_word)
        .filter(|&i| i != new_start)
        .collect();
    let next = spots
        .iter()
        .find(|&&i| i >= cursor)
        .or_else(|| spots.first())?;
    Some(Prediction {
        offset: *next,
        old: old_word.to_string(),
        new: new_word.to_string(),
    })
}

/// Shorten one side of an edit for the prompt.
fn clip(text: &str) -> String {
    if text.chars().count() <= EDIT_CHARS {
        return text.to_string();
    }
    let cut: String = text.chars().take(EDIT_CHARS).collect();
    format!("{cut}…")
}

/// The code around `cursor`: whole lines, [`WINDOW_LINES`] each way.
fn window(text: &str, cursor: usize) -> (usize, usize) {
    let cursor = cursor.min(text.len());
    let start = text[..cursor]
        .match_indices('\n')
        .rev()
        .nth(WINDOW_LINES)
        .map_or(0, |(i, _)| i + 1);
    let end = text[cursor..]
        .match_indices('\n')
        .nth(WINDOW_LINES)
        .map_or(text.len(), |(i, _)| cursor + i + 1);
    (start, end)
}

/// The system and user messages that ask the model for the next edit.
pub fn prompt(language: &str, text: &str, cursor: usize, history: &[Edit]) -> (String, String) {
    let system = format!(
        "You predict the next edit a developer will make in a {language} file, \
         from the edits they just made. Answer with exactly one block:\n\
         <<<<<<< FIND\n\
         (one or more complete lines copied exactly from the code, without the \
         {CURSOR} marker)\n\
         =======\n\
         (what those lines should become)\n\
         >>>>>>> REPLACE\n\
         The change must continue what the recent edits started (the same \
         rename, the same fix, the matching update elsewhere). Do not repeat or \
         undo an edit already made. If there is no clear next edit, answer NONE. \
         No explanation, no code fences."
    );
    let mut user = String::from("Recent edits, oldest first:\n");
    for edit in history {
        user.push_str("--- removed\n");
        user.push_str(&clip(&edit.old));
        user.push_str("\n+++ added\n");
        user.push_str(&clip(&edit.new));
        user.push('\n');
    }
    let cursor = cursor.min(text.len());
    let (start, end) = window(text, cursor);
    user.push_str("\nThe code now:\n");
    user.push_str(&text[start..cursor]);
    user.push_str(CURSOR);
    user.push_str(&text[cursor..end]);
    (system, user)
}

/// The prediction in the model's `answer`, checked against `text`: the FIND
/// lines must be whole lines of the code near `cursor` (the closest match
/// wins), small enough, and differ from what replaces them.
pub fn parse(answer: &str, text: &str, cursor: usize) -> Option<Prediction> {
    let answer = answer.trim();
    let body = answer.split_once("<<<<<<< FIND")?.1;
    let (find, rest) = body.split_once("=======")?;
    let replace = rest.split_once(">>>>>>> REPLACE")?.0;
    let strip = |s: &str| {
        let s = s.replace(CURSOR, "");
        let s = s.strip_prefix('\n').unwrap_or(&s).to_string();
        s.strip_suffix('\n').unwrap_or(&s).to_string()
    };
    let find = strip(find);
    let replace = strip(replace);
    if find.trim().is_empty()
        || find == replace
        || find.lines().count() > MAX_LINES
        || replace.lines().count() > MAX_LINES
    {
        return None;
    }
    let (start, end) = window(text, cursor);
    let near = &text[start..end];
    let whole_lines = |i: usize| {
        let at = start + i;
        let after = at + find.len();
        (at == 0 || text.as_bytes()[at - 1] == b'\n')
            && (after == text.len() || text.as_bytes()[after] == b'\n')
    };
    let best = near
        .match_indices(find.as_str())
        .map(|(i, _)| i)
        .filter(|&i| whole_lines(i))
        .min_by_key(|&i| (start + i).abs_diff(cursor))?;
    Some(Prediction {
        offset: start + best,
        old: find,
        new: replace,
    })
}

/// Ask the model behind `client` for the next edit.
pub async fn predict_with(
    client: &dyn LlmClient,
    language: &str,
    text: &str,
    cursor: usize,
    history: &[Edit],
) -> Result<Option<Prediction>, String> {
    if history.is_empty() {
        return Ok(None);
    }
    let (system, user) = prompt(language, text, cursor, history);
    let messages = vec![Message::system(system), Message::user(user)];
    let resp = client
        .chat(&messages, &[])
        .await
        .map_err(|e| e.to_string())?;
    let answer = resp.message.content;
    let Some(prediction) = parse(&answer, text, cursor) else {
        return Ok(None);
    };
    // Undoing the latest edit is no prediction.
    let undo = history
        .last()
        .is_some_and(|e| prediction.old.contains(&e.new) && prediction.new.contains(&e.old));
    Ok((!undo).then_some(prediction))
}

/// The next edit for `path`: [`follow_rename`] first, then the small model.
/// Nothing is sent while AI completions are off or the privacy policy denies
/// the file, and a request is recorded in the audit log with `path`.
pub async fn predict(
    settings: &Settings,
    policy: &PrivacyPolicy,
    path: &Path,
    language: &str,
    text: &str,
    cursor: usize,
    history: &[Edit],
) -> Result<Option<Prediction>, String> {
    if let Some(found) = history
        .last()
        .and_then(|latest| follow_rename(text, cursor, latest))
    {
        return Ok(Some(found));
    }
    if !settings.editor.next_edit_model
        || !crate::fim::should_request_fim(settings.editor.ai_completions, policy, path)
    {
        return Ok(None);
    }
    let client = settings
        .build_small_llm_client()
        .map_err(|e| e.to_string())?;
    crate::privacy::audit::scope(
        vec![path.to_path_buf()],
        predict_with(client.as_ref(), language, text, cursor, history),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::llm::{LlmResponse, StreamEvent};
    use crate::tools::ToolDefinition;
    use crate::PhazeError;
    use std::sync::Mutex;

    fn history_of(steps: &[&str]) -> EditHistory {
        let mut h = EditHistory::new();
        for s in steps {
            h.observe(s);
        }
        h
    }

    #[test]
    fn an_edit_is_what_changed_between_two_texts() {
        let e = Edit::between("let count = 1;", "let total = 1;").unwrap();
        assert_eq!(
            (e.offset, e.old.as_str(), e.new.as_str()),
            (4, "count", "total")
        );
        assert_eq!(Edit::between("same", "same"), None);
        // Multi-byte text is cut at character boundaries.
        let e = Edit::between("naïve x", "naïf x").unwrap();
        assert_eq!((e.old.as_str(), e.new.as_str()), ("ve", "f"));
        // A pure insertion.
        let e = Edit::between("ab", "aXb").unwrap();
        assert_eq!((e.offset, e.old.as_str(), e.new.as_str()), (1, "", "X"));
    }

    #[test]
    fn typing_more_of_a_word_extends_the_edit_instead_of_adding_one() {
        let h = history_of(&[
            "let count = 1;\nuse(count);",
            "let tot = 1;\nuse(count);",
            "let total = 1;\nuse(count);",
        ]);
        let edits: Vec<_> = h.edits().collect();
        assert_eq!(edits.len(), 1, "{edits:?}");
        assert_eq!(
            (edits[0].old.as_str(), edits[0].new.as_str()),
            ("count", "total")
        );

        // Typing it back as it was leaves no edit.
        let h = history_of(&["a = 1", "a = 12", "a = 1"]);
        assert_eq!(h.edits().count(), 0);

        // An edit elsewhere is a new one; only the latest few are kept.
        let mut lines = vec!["line".to_string(); 10];
        let mut h = EditHistory::new();
        h.observe(&lines.join("\n"));
        for i in 0..10 {
            lines[i] = format!("edit {i}");
            h.observe(&lines.join("\n"));
        }
        assert_eq!(h.edits().count(), HISTORY);
        assert_eq!(h.latest().unwrap().new, "edit 9");
    }

    #[test]
    fn a_rename_is_followed_to_the_next_use_of_the_old_name() {
        let before = "fn f(count: u32) {\n    let a = count + 1;\n    print(count);\n}\n";
        let after = before.replacen("count", "total", 1);
        let h = history_of(&[before, &after]);
        let cursor = after.find("total").unwrap() + 5;
        let p = follow_rename(&after, cursor, h.latest().unwrap()).unwrap();
        assert_eq!((p.old.as_str(), p.new.as_str()), ("count", "total"));
        assert_eq!(p.offset, after.find("count + 1").unwrap());
        assert_eq!(p.line_in(&after), 1);

        // Taking it moves on to the next one, then none are left.
        let after2 = p.apply(&after).unwrap();
        let h2 = history_of(&[&after, &after2]);
        let p2 = follow_rename(&after2, p.offset + 5, h2.latest().unwrap()).unwrap();
        assert_eq!(p2.offset, after2.find("count)").unwrap());
        let after3 = p2.apply(&after2).unwrap();
        let h3 = history_of(&[&after2, &after3]);
        assert_eq!(
            follow_rename(&after3, p2.offset, h3.latest().unwrap()),
            None
        );
        assert!(!after3.contains("count"));
    }

    #[test]
    fn only_whole_words_are_followed_and_the_search_wraps() {
        let before = "counter(); count(); recount; count;";
        let after = before.replacen("count()", "total()", 1);
        let h = history_of(&[before, &after]);
        // Cursor at the end: the wrap finds the next whole word "count".
        let p = follow_rename(&after, after.len(), h.latest().unwrap()).unwrap();
        assert_eq!(p.offset, after.rfind("count;").unwrap());
        // Edits that are not word renames predict nothing.
        let h = history_of(&["a + b; a + c;", "a * b; a + c;"]);
        assert_eq!(follow_rename("a * b; a + c;", 0, h.latest().unwrap()), None);
    }

    #[test]
    fn a_prediction_is_dropped_once_the_text_under_it_changes() {
        let p = Prediction {
            offset: 4,
            old: "count".into(),
            new: "total".into(),
        };
        assert_eq!(p.apply("let count;").as_deref(), Some("let total;"));
        assert_eq!(p.apply("let cont;"), None);
        assert_eq!(p.apply("x"), None);
    }

    #[test]
    fn the_models_answer_must_match_whole_lines_near_the_cursor() {
        let text = "a\nlet x = old(1);\nb\nlet x = old(1);\nc\n";
        let cursor = text.find('c').unwrap();
        let answer = "<<<<<<< FIND\nlet x = old(1);\n=======\nlet x = new(1);\n>>>>>>> REPLACE";
        let p = parse(answer, text, cursor).unwrap();
        // The match closest to the cursor.
        assert_eq!(p.offset, text.rfind("let x").unwrap());
        assert_eq!(p.new, "let x = new(1);");
        // Part of a line, an unchanged block, NONE and junk are refused.
        let partial = "<<<<<<< FIND\nold(1)\n=======\nnew(1)\n>>>>>>> REPLACE";
        assert_eq!(parse(partial, text, cursor), None);
        let same = "<<<<<<< FIND\nb\n=======\nb\n>>>>>>> REPLACE";
        assert_eq!(parse(same, text, cursor), None);
        assert_eq!(parse("NONE", text, cursor), None);
        let missing = "<<<<<<< FIND\nnot here\n=======\nx\n>>>>>>> REPLACE";
        assert_eq!(parse(missing, text, cursor), None);
    }

    /// Answers every request with a fixed reply and keeps what it was sent.
    struct Fixed(String, Mutex<Vec<String>>);

    #[async_trait::async_trait]
    impl LlmClient for Fixed {
        async fn chat(
            &self,
            messages: &[Message],
            _tools: &[ToolDefinition],
        ) -> Result<LlmResponse, PhazeError> {
            let sent = messages.iter().map(|m| m.content.clone()).collect();
            *self.1.lock().unwrap() = sent;
            Ok(LlmResponse {
                message: Message::assistant(self.0.clone()),
                usage: None,
            })
        }
        async fn chat_stream(
            &self,
            _messages: &[Message],
            _tools: &[ToolDefinition],
        ) -> Result<futures::channel::mpsc::UnboundedReceiver<StreamEvent>, PhazeError> {
            Err(PhazeError::Other("not used".into()))
        }
    }

    #[tokio::test]
    async fn the_model_sees_the_edits_and_the_code_and_its_answer_is_checked() {
        let before =
            "fn area(w: f32, h: f32) -> f32 {\n    w * h\n}\nfn main() {\n    area(1.0, 2.0);\n}\n";
        let after = before.replace("h: f32) -> f32", "h: f32, d: f32) -> f32");
        let h = history_of(&[before, &after]);
        let history: Vec<Edit> = h.edits().cloned().collect();
        let cursor = after.find("d: f32").unwrap() + 6;
        let model = Fixed(
            "<<<<<<< FIND\n    area(1.0, 2.0);\n=======\n    area(1.0, 2.0, 3.0);\n>>>>>>> REPLACE"
                .into(),
            Mutex::new(Vec::new()),
        );
        let p = predict_with(&model, "rust", &after, cursor, &history)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(p.new, "    area(1.0, 2.0, 3.0);");
        assert_eq!(
            p.apply(&after).unwrap(),
            after.replace("area(1.0, 2.0)", "area(1.0, 2.0, 3.0)")
        );
        let sent = model.1.lock().unwrap().join("\n");
        assert!(sent.contains("+++ added\n, d: f32"), "{sent}");
        assert!(sent.contains("d: f32<|cursor|>) -> f32"), "{sent}");

        // An answer that undoes the latest edit is no prediction.
        let undo = Fixed(
            "<<<<<<< FIND\nfn area(w: f32, h: f32, d: f32) -> f32 {\n=======\nfn area(w: f32, h: f32) -> f32 {\n>>>>>>> REPLACE".into(),
            Mutex::new(Vec::new()),
        );
        assert_eq!(
            predict_with(&undo, "rust", &after, cursor, &history).await,
            Ok(None)
        );
    }

    #[tokio::test]
    async fn a_rename_needs_no_request_and_a_denied_file_sends_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let policy = PrivacyPolicy::parse(dir.path(), "deny = [\"secret/**\"]\n").unwrap();
        let root = policy.root().unwrap().to_path_buf();
        let mut settings = Settings::default();
        settings.editor.ai_completions = true;
        settings.editor.next_edit_model = true;

        // A rename is answered without a model (none is set up here).
        let h = history_of(&["a(count); b(count);", "a(total); b(count);"]);
        let history: Vec<Edit> = h.edits().cloned().collect();
        let text = "a(total); b(count);";
        let p = predict(
            &settings,
            &policy,
            &root.join("src/x.rs"),
            "rust",
            text,
            8,
            &history,
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(p.offset, text.find("count").unwrap());

        // Anything else for a denied file returns before any client is built.
        let h = history_of(&["a + b", "a * b"]);
        let history: Vec<Edit> = h.edits().cloned().collect();
        let denied = root.join("secret/key.rs");
        assert_eq!(
            predict(&settings, &policy, &denied, "rust", "a * b", 3, &history).await,
            Ok(None)
        );
        // And so does a file with AI completions off.
        settings.editor.ai_completions = false;
        assert_eq!(
            predict(
                &settings,
                &policy,
                &root.join("src/x.rs"),
                "rust",
                "a * b",
                3,
                &history
            )
            .await,
            Ok(None)
        );
    }
}
