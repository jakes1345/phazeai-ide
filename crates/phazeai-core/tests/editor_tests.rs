//! Editor-facing analysis in phazeai-core, tested through the real code:
//! the outline and repo map (`analysis::outline`), the linter
//! (`analysis::Linter`) and the text-position helpers the editor and the
//! language-server bridge use (`lsp::text`).
//!
//! Editor behaviour that lives in the UI crate (the word under the cursor,
//! vim keys, the find bar, find-in-files replace) is tested against the UI's
//! own functions in `crates/phazeai-ui/tests/editor_logic_tests.rs`, and the
//! session file in `app.rs` (`session_state_tests`).
//!
//! Run: `cargo test -p phazeai-core --test editor_tests`

use phazeai_core::analysis::{
    extract_symbols_generic, symbols_to_repo_map, CodeAnalysis, Language, Linter, Severity,
    SymbolKind,
};
use phazeai_core::lsp::text::{byte_col, line_text, utf16_col};

// ── 1. Text positions (lsp::text) ────────────────────────────────────────────
//
// The editor keeps byte offsets; language servers count columns in UTF-16
// units. These are the conversions the bridge makes on every request.

#[test]
fn line_text_gives_each_line_without_its_break() {
    let text = "first\nsecond\r\nthird";
    assert_eq!(line_text(text, 0), Some("first"));
    assert_eq!(line_text(text, 1), Some("second"));
    assert_eq!(line_text(text, 2), Some("third"));
    assert_eq!(line_text(text, 3), None);
}

#[test]
fn line_text_of_an_empty_line_is_empty() {
    assert_eq!(line_text("a\n\nb", 1), Some(""));
}

#[test]
fn ascii_columns_are_the_same_in_bytes_and_utf16() {
    let line = "let x = 5;";
    for byte in 0..=line.len() {
        assert_eq!(utf16_col(line, byte) as usize, byte);
        assert_eq!(byte_col(line, byte as u32), byte);
    }
}

#[test]
fn columns_after_wide_characters_count_utf16_units() {
    // "é" is 2 bytes and 1 UTF-16 unit; "😀" is 4 bytes and 2 units.
    let line = "é😀x";
    let x = line.find('x').unwrap();
    assert_eq!(utf16_col(line, x), 3);
    assert_eq!(byte_col(line, 3), x);
}

#[test]
fn a_column_inside_a_character_lands_on_its_start() {
    let line = "😀x";
    assert_eq!(byte_col(line, 1), 0, "half of the emoji's surrogate pair");
    assert_eq!(utf16_col(line, 2), 0, "a byte inside the emoji");
}

#[test]
fn columns_past_the_end_clamp_to_the_end() {
    assert_eq!(byte_col("abc", 99), 3);
    assert_eq!(utf16_col("abc", 99), 3);
}

#[test]
fn byte_and_utf16_columns_round_trip() {
    let line = "fn größe(x: &str) -> 😀 {}";
    for (byte, _) in line.char_indices() {
        assert_eq!(byte_col(line, utf16_col(line, byte)), byte);
    }
}

// ── 2. Code analysis: outline symbol extraction ───────────────────────────────

// ── outline::extract_symbols_generic (Rust) ──────────────────────────────────

#[test]
fn outline_rust_detects_free_functions() {
    let src = r#"
pub fn hello() {}
fn private_fn(x: i32) -> i32 { x }
pub async fn async_handler() {}
"#;
    let symbols = extract_symbols_generic(src, "rs");
    let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"hello"), "expected 'hello' in {names:?}");
    assert!(
        names.contains(&"private_fn"),
        "expected 'private_fn' in {names:?}"
    );
    assert!(
        names.contains(&"async_handler"),
        "expected 'async_handler' in {names:?}"
    );
}

#[test]
fn outline_rust_function_kind_is_function() {
    let src = "pub fn standalone() {}\n";
    let symbols = extract_symbols_generic(src, "rs");
    let sym = symbols.iter().find(|s| s.name == "standalone").unwrap();
    assert_eq!(sym.kind, SymbolKind::Function);
}

#[test]
fn outline_rust_detects_structs() {
    let src = "pub struct Foo {}\nstruct Bar;\n";
    let symbols = extract_symbols_generic(src, "rs");
    let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"Foo"), "expected 'Foo' in {names:?}");
    assert!(names.contains(&"Bar"), "expected 'Bar' in {names:?}");
}

#[test]
fn outline_rust_detects_enums() {
    let src = "pub enum Color { Red, Green, Blue }\nenum Status { Ok, Err }\n";
    let symbols = extract_symbols_generic(src, "rs");
    let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"Color"), "expected 'Color' in {names:?}");
    assert!(names.contains(&"Status"), "expected 'Status' in {names:?}");
}

#[test]
fn outline_rust_enum_kind_is_enum() {
    let src = "pub enum MyEnum { A, B }\n";
    let symbols = extract_symbols_generic(src, "rs");
    let sym = symbols.iter().find(|s| s.name == "MyEnum").unwrap();
    assert_eq!(sym.kind, SymbolKind::Enum);
}

#[test]
fn outline_rust_detects_traits() {
    let src = "pub trait Drawable {}\ntrait Private {}\n";
    let symbols = extract_symbols_generic(src, "rs");
    let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
    assert!(
        names.contains(&"Drawable"),
        "expected 'Drawable' in {names:?}"
    );
    assert!(
        names.contains(&"Private"),
        "expected 'Private' in {names:?}"
    );
}

#[test]
fn outline_rust_trait_kind_is_trait() {
    let src = "pub trait MyTrait {}\n";
    let symbols = extract_symbols_generic(src, "rs");
    let sym = symbols.iter().find(|s| s.name == "MyTrait").unwrap();
    assert_eq!(sym.kind, SymbolKind::Trait);
}

#[test]
fn outline_rust_detects_modules() {
    let src = "pub mod utils;\nmod internal;\n";
    let symbols = extract_symbols_generic(src, "rs");
    let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"utils"), "expected 'utils' in {names:?}");
    assert!(
        names.contains(&"internal"),
        "expected 'internal' in {names:?}"
    );
}

#[test]
fn outline_rust_impl_block_produces_methods() {
    let src = r#"
struct Counter;

impl Counter {
    pub fn new() -> Self { Counter }
    fn increment(&mut self) {}
}
"#;
    let symbols = extract_symbols_generic(src, "rs");
    // The impl block should produce a Struct symbol with Method children
    let impl_sym = symbols
        .iter()
        .find(|s| s.name == "Counter" && !s.children.is_empty());
    assert!(
        impl_sym.is_some(),
        "expected impl Counter block with children; got {symbols:?}"
    );
    let children: Vec<&str> = impl_sym
        .unwrap()
        .children
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert!(
        children.contains(&"new"),
        "expected 'new' in children {children:?}"
    );
    assert!(
        children.contains(&"increment"),
        "expected 'increment' in children {children:?}"
    );
}

#[test]
fn outline_rust_impl_methods_kind_is_method() {
    let src = "impl Foo {\n    pub fn bar() {}\n}\n";
    let symbols = extract_symbols_generic(src, "rs");
    let impl_sym = symbols.iter().find(|s| s.name == "Foo").unwrap();
    let method = impl_sym.children.iter().find(|c| c.name == "bar").unwrap();
    assert_eq!(method.kind, SymbolKind::Method);
}

#[test]
fn outline_rust_trait_for_impl() {
    let src =
        "impl Display for MyType {\n    fn fmt(&self, f: &mut Formatter) -> Result { Ok(()) }\n}\n";
    let symbols = extract_symbols_generic(src, "rs");
    // "impl Display for MyType" → name should be "MyType"
    let impl_sym = symbols.iter().find(|s| s.name == "MyType");
    assert!(
        impl_sym.is_some(),
        "expected 'MyType' from trait impl block; symbols: {symbols:?}"
    );
}

#[test]
fn outline_rust_empty_file_returns_empty() {
    let symbols = extract_symbols_generic("", "rs");
    assert!(symbols.is_empty());
}

#[test]
fn outline_rust_start_line_is_one_based() {
    let src = "fn first() {}\nfn second() {}\n";
    let symbols = extract_symbols_generic(src, "rs");
    let first = symbols.iter().find(|s| s.name == "first").unwrap();
    assert_eq!(first.start_line, 1, "line numbers should be 1-based");
    let second = symbols.iter().find(|s| s.name == "second").unwrap();
    assert_eq!(second.start_line, 2);
}

// ── outline::extract_symbols_generic (Python) ────────────────────────────────

#[test]
fn outline_python_detects_top_level_functions() {
    let src = "def greet(name):\n    return 'Hello ' + name\n\nasync def fetch():\n    pass\n";
    let symbols = extract_symbols_generic(src, "py");
    let names: Vec<&str> = symbols.iter().map(|s| s.name.as_str()).collect();
    assert!(names.contains(&"greet"), "expected 'greet' in {names:?}");
    assert!(names.contains(&"fetch"), "expected 'fetch' in {names:?}");
}

#[test]
fn outline_python_function_kind_is_function() {
    let src = "def standalone():\n    pass\n";
    let symbols = extract_symbols_generic(src, "py");
    let sym = symbols.iter().find(|s| s.name == "standalone").unwrap();
    assert_eq!(sym.kind, SymbolKind::Function);
}

#[test]
fn outline_python_detects_classes() {
    let src = "class Animal:\n    def speak(self):\n        pass\n\nclass Dog(Animal):\n    pass\n";
    let symbols = extract_symbols_generic(src, "py");
    let class_names: Vec<&str> = symbols
        .iter()
        .filter(|s| s.kind == SymbolKind::Class)
        .map(|s| s.name.as_str())
        .collect();
    assert!(
        class_names.contains(&"Animal"),
        "expected 'Animal' in {class_names:?}"
    );
    assert!(
        class_names.contains(&"Dog"),
        "expected 'Dog' in {class_names:?}"
    );
}

#[test]
fn outline_python_class_methods_are_children() {
    let src = "class MyClass:\n    def __init__(self):\n        pass\n    def method(self):\n        pass\n";
    let symbols = extract_symbols_generic(src, "py");
    let class_sym = symbols
        .iter()
        .find(|s| s.kind == SymbolKind::Class)
        .expect("expected a Class symbol");
    assert_eq!(class_sym.name, "MyClass");
    let child_names: Vec<&str> = class_sym.children.iter().map(|c| c.name.as_str()).collect();
    assert!(
        child_names.contains(&"__init__"),
        "expected '__init__' in children {child_names:?}"
    );
    assert!(
        child_names.contains(&"method"),
        "expected 'method' in children {child_names:?}"
    );
}

#[test]
fn outline_python_class_methods_kind_is_method() {
    let src = "class A:\n    def foo(self):\n        pass\n";
    let symbols = extract_symbols_generic(src, "py");
    let class_sym = symbols
        .iter()
        .find(|s| s.kind == SymbolKind::Class)
        .unwrap();
    let method = class_sym.children.iter().find(|c| c.name == "foo").unwrap();
    assert_eq!(method.kind, SymbolKind::Method);
}

#[test]
fn outline_python_empty_file_returns_empty() {
    let symbols = extract_symbols_generic("", "py");
    assert!(symbols.is_empty());
}

#[test]
fn outline_python_function_only_file() {
    let src = "def only_fn():\n    return 42\n";
    let symbols = extract_symbols_generic(src, "py");
    assert_eq!(symbols.len(), 1);
    assert_eq!(symbols[0].name, "only_fn");
}

// ── symbols_to_repo_map ───────────────────────────────────────────────────────

#[test]
fn repo_map_contains_function_names() {
    let src = "pub fn alpha() {}\npub fn beta() {}\n";
    let symbols = extract_symbols_generic(src, "rs");
    let map = symbols_to_repo_map(std::path::Path::new("src/lib.rs"), &symbols);
    assert!(map.contains("alpha"), "repo map: {map}");
    assert!(map.contains("beta"), "repo map: {map}");
}

#[test]
fn repo_map_contains_filename() {
    let src = "pub fn foo() {}\n";
    let symbols = extract_symbols_generic(src, "rs");
    let map = symbols_to_repo_map(std::path::Path::new("src/main.rs"), &symbols);
    assert!(map.contains("main.rs"), "repo map: {map}");
}

#[test]
fn repo_map_contains_struct_and_enum() {
    let src = "pub struct Config {}\npub enum Mode { A, B }\n";
    let symbols = extract_symbols_generic(src, "rs");
    let map = symbols_to_repo_map(std::path::Path::new("config.rs"), &symbols);
    assert!(map.contains("Config"), "repo map: {map}");
    assert!(map.contains("Mode"), "repo map: {map}");
}

#[test]
fn repo_map_empty_source_shows_only_filename() {
    let symbols = extract_symbols_generic("", "rs");
    let map = symbols_to_repo_map(std::path::Path::new("empty.rs"), &symbols);
    assert!(map.contains("empty.rs"));
    // No extra symbol lines
    let lines: Vec<&str> = map.lines().filter(|l| !l.trim().is_empty()).collect();
    assert_eq!(lines.len(), 1, "expected only filename line; got: {map}");
}

// ── 3. Linter (analysis::Linter) ─────────────────────────────────────────────

fn lint(code: &str, lang: Language) -> CodeAnalysis {
    Linter::analyze(code, lang)
}

#[test]
fn languages_from_file_extensions() {
    assert_eq!(Language::from_extension("rs"), Language::Rust);
    assert_eq!(Language::from_extension("py"), Language::Python);
    assert_eq!(Language::from_extension("jsx"), Language::JavaScript);
    assert_eq!(Language::from_extension("tsx"), Language::TypeScript);
    assert_eq!(Language::from_extension("md"), Language::Other);
}

#[test]
fn linter_python_bare_except_with_a_space_is_flagged() {
    let a = lint("try:\n    x()\nexcept :\n    pass\n", Language::Python);
    assert!(a
        .issues
        .iter()
        .any(|i| i.line == 3 && i.severity == Severity::Warning));
}

#[test]
fn linter_js_var_needs_a_word_boundary() {
    let a = lint("let myvar = 1;\nvar\tx = 2;\n", Language::JavaScript);
    let lines: Vec<usize> = a
        .issues
        .iter()
        .filter(|i| i.message.contains("var"))
        .map(|i| i.line)
        .collect();
    assert_eq!(lines, vec![2], "only the real `var` declaration");
}

#[test]
fn linter_typescript_uses_the_javascript_rules() {
    let a = lint("var x = 1;\n", Language::TypeScript);
    assert!(a.issues.iter().any(|i| i.severity == Severity::Warning));
}

#[test]
fn linter_todo_column_points_at_the_word() {
    let a = lint("let x = 1; // TODO: tidy\n", Language::Rust);
    let todo = a
        .issues
        .iter()
        .find(|i| i.message.contains("TODO"))
        .unwrap();
    assert_eq!(todo.column, "let x = 1; // ".len());
}

#[test]
fn linter_todo_inside_a_longer_word_is_not_flagged() {
    let a = lint("// todos and a hackathon\n", Language::Other);
    assert!(
        !a.issues.iter().any(|i| i.message.contains("TODO")),
        "{:?}",
        a.issues
    );
}

#[test]
fn linter_other_languages_get_only_the_generic_rules() {
    let a = lint("x.unwrap()\nvar y\n", Language::Other);
    assert!(a.issues.is_empty(), "{:?}", a.issues);
}

// ── Linter: Rust diagnostics ──────────────────────────────────────────────────

#[test]
fn linter_rust_flags_unwrap() {
    let code = "let x = some_opt.unwrap();";
    let analysis = lint(code, Language::Rust);
    let warnings: Vec<_> = analysis
        .issues
        .iter()
        .filter(|i| i.severity == Severity::Warning && i.message.contains("unwrap"))
        .collect();
    assert!(
        !warnings.is_empty(),
        "expected unwrap warning; issues: {:?}",
        analysis.issues
    );
}

#[test]
fn linter_rust_unwrap_line_number_is_correct() {
    let code = "fn foo() {\n    let x = v.unwrap();\n}\n";
    let analysis = lint(code, Language::Rust);
    let unwrap_issue = analysis
        .issues
        .iter()
        .find(|i| i.message.contains("unwrap"))
        .expect("expected unwrap issue");
    assert_eq!(unwrap_issue.line, 2, "unwrap is on line 2");
}

#[test]
fn linter_rust_clean_code_has_no_warnings() {
    let code = "fn add(a: i32, b: i32) -> i32 { a + b }\n";
    let analysis = lint(code, Language::Rust);
    let warnings: Vec<_> = analysis
        .issues
        .iter()
        .filter(|i| i.severity == Severity::Warning)
        .collect();
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");
}

#[test]
fn linter_rust_clone_without_ref_is_info() {
    let code = "let s = name.clone();";
    let analysis = lint(code, Language::Rust);
    let info: Vec<_> = analysis
        .issues
        .iter()
        .filter(|i| i.severity == Severity::Info && i.message.contains("clone"))
        .collect();
    assert!(
        !info.is_empty(),
        "expected clone info; issues: {:?}",
        analysis.issues
    );
}

#[test]
fn linter_rust_clone_with_ref_not_flagged() {
    // Line contains '&' so should not trigger the clone diagnostic
    let code = "let s = &name.clone();";
    let analysis = lint(code, Language::Rust);
    let clone_issues: Vec<_> = analysis
        .issues
        .iter()
        .filter(|i| i.message.contains("clone"))
        .collect();
    assert!(
        clone_issues.is_empty(),
        "should not flag clone when & is present: {clone_issues:?}"
    );
}

#[test]
fn linter_rust_metrics_function_count() {
    let code = "fn a() {}\nfn b() {}\nfn c() {}\n";
    let analysis = lint(code, Language::Rust);
    assert_eq!(analysis.metrics.function_count, 3);
}

#[test]
fn linter_rust_metrics_lines_of_code_excludes_blanks() {
    let code = "fn a() {}\n\n\nfn b() {}\n";
    let analysis = lint(code, Language::Rust);
    assert_eq!(analysis.metrics.lines_of_code, 2);
}

#[test]
fn linter_rust_complexity_increases_with_branches() {
    let simple = "fn a() { return 1; }\n";
    let complex = "fn a() { if true { for i in 0..10 { while x { if y {} } } } }\n";
    let simple_score = lint(simple, Language::Rust).metrics.complexity_score;
    let complex_score = lint(complex, Language::Rust).metrics.complexity_score;
    assert!(
        complex_score > simple_score,
        "complex ({complex_score}) should score higher than simple ({simple_score})"
    );
}

#[test]
fn linter_rust_complexity_capped_at_10() {
    // Lots of branches — should not exceed 10.0
    let code = "if a { if b { if c { if d { if e { if f { if g { if h { if i { if j {} } } } } } } } } }\n";
    let analysis = lint(code, Language::Rust);
    assert!(
        analysis.metrics.complexity_score <= 10.0,
        "complexity exceeded cap: {}",
        analysis.metrics.complexity_score
    );
}

// ── Linter: Python diagnostics ────────────────────────────────────────────────

#[test]
fn linter_python_bare_except_is_warning() {
    let code = "try:\n    pass\nexcept:\n    pass\n";
    let analysis = lint(code, Language::Python);
    let warnings: Vec<_> = analysis
        .issues
        .iter()
        .filter(|i| i.severity == Severity::Warning && i.message.contains("Bare except"))
        .collect();
    assert!(
        !warnings.is_empty(),
        "expected bare-except warning; issues: {:?}",
        analysis.issues
    );
}

#[test]
fn linter_python_bare_except_line_number() {
    let code = "try:\n    risky()\nexcept:\n    pass\n";
    let analysis = lint(code, Language::Python);
    let issue = analysis
        .issues
        .iter()
        .find(|i| i.message.contains("Bare except"))
        .expect("expected bare-except issue");
    assert_eq!(issue.line, 3, "bare except is on line 3");
}

#[test]
fn linter_python_specific_except_not_flagged() {
    let code = "try:\n    risky()\nexcept ValueError:\n    pass\n";
    let analysis = lint(code, Language::Python);
    let bare: Vec<_> = analysis
        .issues
        .iter()
        .filter(|i| i.message.contains("Bare except"))
        .collect();
    assert!(
        bare.is_empty(),
        "specific except should not be flagged: {bare:?}"
    );
}

#[test]
fn linter_python_counts_def_as_function() {
    let code = "def foo():\n    pass\ndef bar():\n    pass\n";
    let analysis = lint(code, Language::Python);
    assert_eq!(analysis.metrics.function_count, 2);
}

// ── Linter: JavaScript diagnostics ───────────────────────────────────────────

#[test]
fn linter_js_var_is_warning() {
    let code = "var x = 42;\n";
    let analysis = lint(code, Language::JavaScript);
    let warnings: Vec<_> = analysis
        .issues
        .iter()
        .filter(|i| i.severity == Severity::Warning && i.message.contains("var"))
        .collect();
    assert!(
        !warnings.is_empty(),
        "expected var warning; issues: {:?}",
        analysis.issues
    );
}

#[test]
fn linter_js_let_const_not_flagged() {
    let code = "let x = 1;\nconst Y = 2;\n";
    let analysis = lint(code, Language::JavaScript);
    let var_issues: Vec<_> = analysis
        .issues
        .iter()
        .filter(|i| i.message.contains("var"))
        .collect();
    assert!(
        var_issues.is_empty(),
        "let/const should not be flagged: {var_issues:?}"
    );
}

// ── Linter: generic cross-language rules ─────────────────────────────────────

#[test]
fn linter_generic_flags_todo_comment() {
    let code = "// TODO: fix this later\nfn work() {}\n";
    let analysis = lint(code, Language::Rust);
    let todos: Vec<_> = analysis
        .issues
        .iter()
        .filter(|i| i.message.contains("TODO"))
        .collect();
    assert!(
        !todos.is_empty(),
        "expected TODO issue; issues: {:?}",
        analysis.issues
    );
}

#[test]
fn linter_generic_flags_fixme_comment() {
    let code = "# FIXME: this is broken\ndef bad(): pass\n";
    let analysis = lint(code, Language::Python);
    let fixme: Vec<_> = analysis
        .issues
        .iter()
        .filter(|i| i.message.contains("TODO"))
        .collect();
    assert!(
        !fixme.is_empty(),
        "expected FIXME issue; issues: {:?}",
        analysis.issues
    );
}

#[test]
fn linter_generic_long_line_is_info() {
    let long_line = "x".repeat(130);
    let analysis = lint(&long_line, Language::Rust);
    let long: Vec<_> = analysis
        .issues
        .iter()
        .filter(|i| i.message.contains("too long"))
        .collect();
    assert!(
        !long.is_empty(),
        "expected long-line info; issues: {:?}",
        analysis.issues
    );
    assert_eq!(long[0].column, 120);
}

#[test]
fn linter_generic_normal_line_not_flagged() {
    let code = "fn short_fn() {}\n";
    let analysis = lint(code, Language::Rust);
    let long: Vec<_> = analysis
        .issues
        .iter()
        .filter(|i| i.message.contains("too long"))
        .collect();
    assert!(long.is_empty(), "no long-line issues expected: {long:?}");
}
