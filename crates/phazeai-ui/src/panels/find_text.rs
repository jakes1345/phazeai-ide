//! The editor's find bar: which byte ranges of a file match the query, and
//! what each match becomes on Replace. The find bar's memo and its Replace /
//! Replace All effects call these, so what the tests check is what the bar
//! does.

/// The find bar's toggles.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FindOptions {
    /// Match case exactly (off: any case).
    pub case_sensitive: bool,
    /// The query is a regular expression.
    pub regex: bool,
    /// Only matches with no letter, digit or `_` on either side (literal
    /// queries only).
    pub whole_word: bool,
}

/// The query or replacement as typed: `\n` and `\t` stand for a line break and
/// a tab, so a single-line box can hold multi-line text.
pub fn unescape(typed: &str) -> String {
    typed.replace("\\n", "\n").replace("\\t", "\t")
}

fn regex_for(query: &str, opts: FindOptions) -> Option<regex::Regex> {
    let pattern = if opts.regex {
        query.to_string()
    } else {
        regex::escape(&unescape(query))
    };
    regex::RegexBuilder::new(&pattern)
        .case_insensitive(!opts.case_sensitive)
        .build()
        .ok()
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The byte ranges of `text` that match `query`, in order and without
/// overlaps. An empty query, an empty match or an invalid regex gives none.
/// The ranges are always on character boundaries of `text`, also when the
/// search ignores case.
pub fn find_matches(text: &str, query: &str, opts: FindOptions) -> Vec<(usize, usize)> {
    if query.is_empty() {
        return Vec::new();
    }
    let Some(re) = regex_for(query, opts) else {
        return Vec::new();
    };
    let mut ranges: Vec<(usize, usize)> = re
        .find_iter(text)
        .filter(|m| m.start() < m.end())
        .map(|m| (m.start(), m.end()))
        .collect();
    if opts.whole_word && !opts.regex {
        ranges.retain(|&(start, end)| {
            let before = text[..start]
                .chars()
                .next_back()
                .is_none_or(|c| !is_word_char(c));
            let after = text[end..].chars().next().is_none_or(|c| !is_word_char(c));
            before && after
        });
    }
    ranges
}

/// What the match at `start..end` of `text` becomes when replaced with
/// `replacement` (as typed). In regex mode `$1`, `${name}` and `$0` name the
/// match's groups, and `$$` is a `$`; otherwise the replacement is literal.
pub fn replacement_for(
    text: &str,
    start: usize,
    end: usize,
    query: &str,
    replacement: &str,
    opts: FindOptions,
) -> String {
    let literal = unescape(replacement);
    if !opts.regex {
        return literal;
    }
    let Some(re) = regex_for(query, opts) else {
        return literal;
    };
    match re.captures_at(text, start) {
        Some(caps)
            if caps
                .get(0)
                .is_some_and(|m| m.start() == start && m.end() == end) =>
        {
            let mut out = String::new();
            caps.expand(&literal, &mut out);
            out
        }
        _ => literal,
    }
}

/// `text` with every match of `query` replaced, as Replace All leaves it.
pub fn replace_all(text: &str, query: &str, replacement: &str, opts: FindOptions) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (start, end) in find_matches(text, query, opts) {
        out.push_str(&text[last..start]);
        out.push_str(&replacement_for(text, start, end, query, replacement, opts));
        last = end;
    }
    out.push_str(&text[last..]);
    out
}
