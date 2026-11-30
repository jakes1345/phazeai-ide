//! Passing-test and build-step lines folded out of command output.
//!
//! Running the tests is the command an agent runs most, and test runners
//! print a line for every test that passed: `cargo test` prints
//! `test a::b ... ok` for each of this repository's 709 core tests, and
//! `go test -v`, `pytest -v`, `python -m unittest -v`, nextest, Jest and
//! Vitest do the same. Builds print a line per dependency (`Compiling serde
//! v1.0.228`). Those lines tell the model nothing the summary line does not;
//! the failures, warnings, errors and summaries are what it acts on.
//!
//! [`fold_routine_lines`] replaces each run of [`MIN_RUN`] or more such lines
//! with one line that counts them and says how to see them in full. Every
//! other line is kept as it was, in order, so a failure keeps its place
//! between the tests around it. Output larger than the `bash` cap used to
//! lose its middle, where a test binary's failures can sit; folded, it
//! usually fits whole.

use std::borrow::Cow;
use std::fmt::Write as _;

/// The shortest run of routine lines that is folded. A shorter one is left
/// alone: its note would cost nearly as much as the lines.
pub const MIN_RUN: usize = 4;

/// What a routine line reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// A test that passed.
    Passed,
    /// A test that was skipped on purpose (`... ignored` in Rust).
    Ignored,
    /// A test that started (`go test -v` prints `=== RUN`, `PAUSE`, `CONT`).
    Started,
    /// A build step for one package (`Compiling`, `Checking`, `Downloaded`).
    Built,
}

/// The cargo verbs printed once per package. `Finished`, `Running`,
/// `Updating` and the like are printed once per command and are kept.
const BUILD_VERBS: [&str; 6] = [
    "Compiling",
    "Checking",
    "Downloaded",
    "Documenting",
    "Fresh",
    "Adding",
];

/// What `line` reports, when it is one of the routine lines.
fn kind(line: &str) -> Option<Kind> {
    let t = line.trim();
    if t.is_empty() {
        return None;
    }
    // Rust (libtest) and Python unittest -v: `test x ... ok`, `x (m.C.x) ... ok`.
    if t.ends_with(" ... ok") {
        return Some(Kind::Passed);
    }
    // libtest: `test x ... ignored` or `test x ... ignored, reason`.
    if t.starts_with("test ") && (t.ends_with(" ... ignored") || t.contains(" ... ignored, ")) {
        return Some(Kind::Ignored);
    }
    // cargo nextest: `PASS [   0.012s] crate tests::x`.
    if let Some(rest) = t.strip_prefix("PASS [") {
        if rest.contains("] ") {
            return Some(Kind::Passed);
        }
    }
    // go test -v: `--- PASS: TestX (0.00s)`, indented for subtests.
    if t.starts_with("--- PASS: ") && t.ends_with("s)") {
        return Some(Kind::Passed);
    }
    if ["=== RUN ", "=== PAUSE ", "=== CONT "]
        .iter()
        .any(|p| t.starts_with(p))
    {
        return Some(Kind::Started);
    }
    // pytest -v: `tests/x.py::test_y PASSED [ 10%]`, and with xdist
    // `[gw0] [ 10%] PASSED tests/x.py::test_y`.
    if t.contains("::") && (t.contains(" PASSED") || t.contains("] PASSED ")) {
        return Some(Kind::Passed);
    }
    // Jest, Vitest and Mocha: `✓ adds two numbers (3 ms)`.
    if ["✓ ", "✔ ", "√ "].iter().any(|p| t.starts_with(p)) {
        return Some(Kind::Passed);
    }
    // cargo: `   Compiling serde v1.0.228`, right-aligned, one per package.
    if let Some((verb, rest)) = t.split_once(' ') {
        if line.starts_with(' ') && BUILD_VERBS.contains(&verb) && rest.contains(" v") {
            return Some(Kind::Built);
        }
    }
    None
}

/// `s` with every run of [`MIN_RUN`] or more consecutive routine lines
/// (passing tests, test starts, per-package build steps) replaced by one
/// line that counts them. Text with no such run comes back borrowed.
pub fn fold_routine_lines(s: &str) -> Cow<'_, str> {
    let lines: Vec<&str> = s.split('\n').collect();
    let kinds: Vec<Option<Kind>> = lines.iter().map(|l| kind(l)).collect();
    let any_run = kinds
        .windows(MIN_RUN)
        .any(|w| w.iter().all(Option::is_some));
    if !any_run {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len() / 4);
    let mut i = 0;
    while i < lines.len() {
        let run = kinds[i..].iter().take_while(|k| k.is_some()).count();
        if i > 0 {
            out.push('\n');
        }
        if run >= MIN_RUN {
            out.push_str(&note(&kinds[i..i + run]));
            i += run;
        } else {
            out.push_str(lines[i]);
            i += 1;
        }
    }
    Cow::Owned(out)
}

/// The line that stands for a folded run.
fn note(run: &[Option<Kind>]) -> String {
    let count = |k: Kind| run.iter().filter(|r| **r == Some(k)).count();
    let mut parts = Vec::new();
    for (k, one, many) in [
        (Kind::Passed, "test passed", "tests passed"),
        (Kind::Ignored, "test ignored", "tests ignored"),
        (Kind::Started, "test start", "test starts"),
        (Kind::Built, "package build step", "package build steps"),
    ] {
        match count(k) {
            0 => {}
            1 => parts.push(format!("1 {one}")),
            n => parts.push(format!("{n} {many}")),
        }
    }
    let mut note = String::new();
    let _ = write!(
        note,
        "[{} lines folded: {}. To see them, send the output to a file and read it.]",
        run.len(),
        parts.join(", ")
    );
    note
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(prefix: &str, n: usize, suffix: &str) -> String {
        (0..n)
            .map(|i| format!("{prefix}{i}{suffix}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn passing_rust_tests_are_counted_and_failures_kept_in_place() {
        let out = format!(
            "\nrunning 9 tests\n{}\ntest a::broken ... FAILED\n{}\ntest a::slow ... ignored, takes a minute\n\n\
             failures:\n\n---- a::broken stdout ----\nassertion failed\n\n\
             test result: FAILED. 7 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out\n",
            lines("test a::t", 4, " ... ok"),
            lines("test b::t", 3, " ... ok"),
        );
        let folded = fold_routine_lines(&out);
        assert_eq!(
            folded,
            "\nrunning 9 tests\n\
             [4 lines folded: 4 tests passed. To see them, send the output to a file and read it.]\n\
             test a::broken ... FAILED\n\
             [4 lines folded: 3 tests passed, 1 test ignored. To see them, send the output to a file and read it.]\n\n\
             failures:\n\n---- a::broken stdout ----\nassertion failed\n\n\
             test result: FAILED. 7 passed; 1 failed; 1 ignored; 0 measured; 0 filtered out\n"
        );
    }

    #[test]
    fn a_short_run_is_left_alone() {
        let out = format!(
            "running 3 tests\n{}\n\ntest result: ok.",
            lines("test t", 3, " ... ok")
        );
        assert!(matches!(fold_routine_lines(&out), Cow::Borrowed(_)));
    }

    #[test]
    fn each_runner_s_passing_lines_are_recognised() {
        for (label, line) in [
            ("libtest", "test tools::bash::tests::x ... ok"),
            (
                "unittest",
                "test_wrap (test.test_textwrap.WrapTestCase.test_wrap) ... ok",
            ),
            (
                "nextest",
                "        PASS [   0.012s] phazeai-core tools::bash::tests::x",
            ),
            ("go", "--- PASS: TestIndex (0.00s)"),
            ("go subtest", "    --- PASS: TestIndex/empty (0.00s)"),
            (
                "pytest",
                "wadllib/tests/test_docs.py::test_x PASSED           [ 33%]",
            ),
            (
                "pytest-xdist",
                "[gw1] [ 50%] PASSED tests/test_a.py::test_b",
            ),
            ("jest", "    ✓ adds two numbers (3 ms)"),
            ("mocha", "  ✔ parses an empty file"),
        ] {
            assert_eq!(kind(line), Some(Kind::Passed), "{label}: {line}");
        }
        assert_eq!(kind("=== RUN   TestIndex"), Some(Kind::Started));
        assert_eq!(kind("   Compiling serde v1.0.228"), Some(Kind::Built));
        assert_eq!(
            kind("    Checking phazeai-core v0.1.0 (/home/me/phazeai-ide/crates/phazeai-core)"),
            Some(Kind::Built)
        );
    }

    #[test]
    fn failures_errors_and_summaries_are_never_folded() {
        for line in [
            "test a::b ... FAILED",
            "--- FAIL: TestIndex (0.00s)",
            "--- SKIP: TestNet (0.00s)",
            "tests/test_a.py::test_b FAILED                         [ 50%]",
            "    ✕ adds two numbers (3 ms)",
            "        FAIL [   0.012s] phazeai-core tools::x",
            "test result: ok. 709 passed; 0 failed; 1 ignored",
            "ok  \tstrings\t0.506s",
            "PASS",
            "    Finished `dev` profile [unoptimized] target(s) in 5.94s",
            "     Running unittests src/lib.rs (target/debug/deps/phazeai_core-1)",
            "    Updating crates.io index",
            "warning: unused variable: `x`",
            "error[E0425]: cannot find value `y` in this scope",
            "Compiling is slow on this machine",
        ] {
            assert_eq!(kind(line), None, "{line}");
        }
    }

    #[test]
    fn a_go_verbose_run_folds_starts_and_passes_together() {
        let mut out = String::new();
        for i in 0..5 {
            out.push_str(&format!("=== RUN   Test{i}\n--- PASS: Test{i} (0.00s)\n"));
        }
        out.push_str("PASS\nok  \tstrings\t0.506s\n");
        assert_eq!(
            fold_routine_lines(&out),
            "[10 lines folded: 5 tests passed, 5 test starts. To see them, send the output to a file and read it.]\n\
             PASS\nok  \tstrings\t0.506s\n"
        );
    }
}
