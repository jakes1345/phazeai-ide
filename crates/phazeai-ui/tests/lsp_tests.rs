//! Language-server layer, tested through the real conversion code in
//! `phazeai_ui::lsp_bridge` and the editor's fold logic: what the IDE makes
//! of a server's diagnostics, hovers, signature help and symbols, the
//! fallbacks it uses when no server runs, and URI ↔ path conversion.
//!
//! No server is needed: each test builds the `lsp_types` value a server would
//! send and calls the function the bridge calls on it.
//!
//! Run: `cargo test -p phazeai-ui --test lsp_tests`

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use lsp_types::{
    DiagnosticSeverity, DocumentSymbol, Hover, HoverContents, MarkupContent, MarkupKind,
    ParameterInformation, ParameterLabel, Position, Range, SignatureHelp, SignatureInformation,
    SymbolKind, Uri,
};
use phazeai_core::lsp::text::{path_to_uri, uri_to_path};
use phazeai_ui::lsp_bridge::{
    code_lens_from_file, declaration_kind_and_name, flatten_symbols, hover_to_string,
    parse_signature_help, parse_symbols_from_file, severity_from_lsp, symbol_kind_str, uri_path,
    DiagSeverity, LspCommand,
};
use phazeai_ui::panels::editor::{detect_fold_ranges, fold_hides_line};

fn range(line: u32) -> Range {
    Range {
        start: Position { line, character: 0 },
        end: Position { line, character: 1 },
    }
}

#[allow(deprecated)] // `deprecated` is a required field of the struct
fn symbol(
    name: &str,
    kind: SymbolKind,
    line: u32,
    children: Vec<DocumentSymbol>,
) -> DocumentSymbol {
    DocumentSymbol {
        name: name.into(),
        detail: None,
        kind,
        tags: None,
        deprecated: None,
        range: range(line),
        selection_range: range(line),
        children: (!children.is_empty()).then_some(children),
    }
}

// ── Diagnostics severity ─────────────────────────────────────────────────────

#[test]
fn severities_map_from_the_protocol() {
    assert_eq!(
        severity_from_lsp(Some(DiagnosticSeverity::ERROR)),
        DiagSeverity::Error
    );
    assert_eq!(
        severity_from_lsp(Some(DiagnosticSeverity::WARNING)),
        DiagSeverity::Warning
    );
    assert_eq!(
        severity_from_lsp(Some(DiagnosticSeverity::INFORMATION)),
        DiagSeverity::Info
    );
    assert_eq!(
        severity_from_lsp(Some(DiagnosticSeverity::HINT)),
        DiagSeverity::Hint
    );
}

#[test]
fn a_diagnostic_without_severity_counts_as_an_error() {
    // The protocol leaves it to the client; the IDE errs on the side of showing it.
    assert_eq!(severity_from_lsp(None), DiagSeverity::Error);
}

// ── Hover ────────────────────────────────────────────────────────────────────

#[test]
fn markdown_hover_is_shown_as_its_text() {
    let hover = Hover {
        contents: HoverContents::Markup(MarkupContent {
            kind: MarkupKind::Markdown,
            value: "```rust\nfn main()\n```".into(),
        }),
        range: None,
    };
    assert_eq!(hover_to_string(hover), "```rust\nfn main()\n```");
}

#[test]
fn several_hover_parts_are_separated_by_a_blank_line() {
    let hover = Hover {
        contents: HoverContents::Array(vec![
            lsp_types::MarkedString::String("first".into()),
            lsp_types::MarkedString::String("second".into()),
        ]),
        range: None,
    };
    assert_eq!(hover_to_string(hover), "first\n\nsecond");
}

// ── Signature help ───────────────────────────────────────────────────────────

fn sig_help(label: &str, params: Vec<ParameterLabel>, active_param: Option<u32>) -> SignatureHelp {
    SignatureHelp {
        signatures: vec![SignatureInformation {
            label: label.into(),
            documentation: None,
            parameters: Some(
                params
                    .into_iter()
                    .map(|label| ParameterInformation {
                        label,
                        documentation: None,
                    })
                    .collect(),
            ),
            active_parameter: None,
        }],
        active_signature: None,
        active_parameter: active_param,
    }
}

#[test]
fn signature_help_with_named_parameters() {
    let sh = sig_help(
        "fn add(a: i32, b: i32) -> i32",
        vec![
            ParameterLabel::Simple("a: i32".into()),
            ParameterLabel::Simple("b: i32".into()),
        ],
        Some(1),
    );
    let r = parse_signature_help(sh).unwrap();
    assert_eq!(r.label, "fn add(a: i32, b: i32) -> i32");
    assert_eq!(r.params, vec!["a: i32", "b: i32"]);
    assert_eq!(r.active_param, 1);
}

#[test]
fn signature_help_parameter_offsets_count_utf16_units() {
    // "größe" has two-byte characters: byte offsets would cut it wrongly.
    let label = "fn set(größe: u32, höhe: u32)";
    let start = label.find("größe").unwrap();
    let units = |byte: usize| label[..byte].encode_utf16().count() as u32;
    let a = [units(start), units(start + "größe: u32".len())];
    let hs = label.find("höhe").unwrap();
    let b = [units(hs), units(hs + "höhe: u32".len())];
    let sh = sig_help(
        label,
        vec![
            ParameterLabel::LabelOffsets(a),
            ParameterLabel::LabelOffsets(b),
        ],
        Some(0),
    );
    let r = parse_signature_help(sh).unwrap();
    assert_eq!(r.params, vec!["größe: u32", "höhe: u32"]);
}

#[test]
fn signature_help_without_signatures_shows_nothing() {
    let sh = SignatureHelp {
        signatures: vec![],
        active_signature: None,
        active_parameter: None,
    };
    assert!(parse_signature_help(sh).is_none());
}

#[test]
fn an_out_of_range_active_signature_means_the_first() {
    let mut sh = sig_help(
        "fn f(x: u8)",
        vec![ParameterLabel::Simple("x: u8".into())],
        None,
    );
    sh.active_signature = Some(7);
    let r = parse_signature_help(sh).unwrap();
    assert_eq!(r.label, "fn f(x: u8)");
}

// ── Document symbols (outline) ───────────────────────────────────────────────

#[test]
fn outline_flattens_nested_symbols_with_their_depth_and_1_based_lines() {
    let tree = vec![
        symbol(
            "Config",
            SymbolKind::STRUCT,
            2,
            vec![symbol("load", SymbolKind::METHOD, 5, vec![])],
        ),
        symbol("main", SymbolKind::FUNCTION, 20, vec![]),
    ];
    let flat = flatten_symbols(&tree, 0);
    let got: Vec<_> = flat
        .iter()
        .map(|s| (s.name.as_str(), s.kind.as_str(), s.line, s.depth))
        .collect();
    assert_eq!(
        got,
        vec![
            ("Config", "struct", 3, 0),
            ("load", "fn", 6, 1),
            ("main", "fn", 21, 0)
        ]
    );
    assert!(
        flat.iter().all(|s| s.path.is_none()),
        "outline symbols are in the open file"
    );
}

#[test]
fn outline_kinds_the_panel_colours() {
    let kinds = [
        (SymbolKind::FUNCTION, "fn"),
        (SymbolKind::STRUCT, "struct"),
        (SymbolKind::ENUM, "enum"),
        (SymbolKind::INTERFACE, "trait"),
        (SymbolKind::MODULE, "mod"),
        (SymbolKind::CONSTANT, "const"),
    ];
    for (kind, want) in kinds {
        let flat = flatten_symbols(&[symbol("x", kind, 0, vec![])], 0);
        assert_eq!(flat[0].kind, want, "{kind:?}");
    }
}

#[test]
fn workspace_symbol_kinds() {
    assert_eq!(symbol_kind_str(SymbolKind::FUNCTION), "fn");
    assert_eq!(symbol_kind_str(SymbolKind::METHOD), "method");
    assert_eq!(symbol_kind_str(SymbolKind::INTERFACE), "trait");
    assert_eq!(symbol_kind_str(SymbolKind::ENUM_MEMBER), "variant");
    assert_eq!(symbol_kind_str(SymbolKind::FIELD), "field");
}

// ── Fallbacks when no language server runs ───────────────────────────────────

#[test]
fn declaration_parsing_skips_visibility_and_modifiers() {
    let cases = [
        ("fn main() {", ("fn", "main")),
        ("pub fn load(path: &Path) {", ("fn", "load")),
        ("pub(crate) async fn fetch() {", ("fn", "fetch")),
        ("pub struct Config {", ("struct", "Config")),
        ("export default function render() {", ("function", "render")),
        ("class Parser:", ("class", "Parser")),
        ("def run(self):", ("def", "run")),
        ("unsafe impl Send for X {}", ("impl", "Send")),
    ];
    for (line, (kind, name)) in cases {
        assert_eq!(
            declaration_kind_and_name(line),
            Some((kind.to_string(), name.to_string())),
            "{line}"
        );
    }
}

#[test]
fn declaration_parsing_refuses_lines_that_are_not_declarations() {
    assert_eq!(declaration_kind_and_name("let x = 5;"), None);
    assert_eq!(declaration_kind_and_name("pub"), None);
    assert_eq!(declaration_kind_and_name("fn ("), None);
    assert_eq!(declaration_kind_and_name(""), None);
}

#[test]
fn file_symbol_scan_finds_rust_declarations() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("lib.rs");
    std::fs::write(
        &file,
        "pub struct Config {\n    x: u8,\n}\n\nimpl Config {\n    pub fn load() -> Self { todo!() }\n}\n\nfn main() {}\n",
    )
    .unwrap();
    let syms = parse_symbols_from_file(&file);
    let names: Vec<_> = syms.iter().map(|s| (s.name.as_str(), s.line)).collect();
    assert!(names.contains(&("Config", 1)), "{names:?}");
    assert!(names.contains(&("main", 9)), "{names:?}");
    assert!(
        names.iter().any(|(n, l)| *n == "load" && *l == 6),
        "{names:?}"
    );
}

#[test]
fn code_lens_fallback_marks_tests_and_functions_on_their_1_based_lines() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("lib.rs");
    std::fs::write(&file, "fn helper() {}\n\n#[test]\nfn it_works() {}\n").unwrap();
    let lenses = code_lens_from_file(&file);
    let got: Vec<_> = lenses.iter().map(|l| (l.line, l.label.as_str())).collect();
    assert!(got.contains(&(3, "Run Test")), "{got:?}");
    assert!(got.iter().any(|(line, _)| *line == 1), "{got:?}");
}

#[test]
fn code_lens_fallback_on_a_missing_file_is_empty() {
    assert!(code_lens_from_file(&PathBuf::from("/no/such/file.rs")).is_empty());
}

// ── URI ↔ path ───────────────────────────────────────────────────────────────

fn uri(s: &str) -> Uri {
    s.parse().expect("valid URI")
}

#[test]
fn file_uris_become_paths() {
    assert_eq!(
        uri_to_path(&uri("file:///home/user/project/src/main.rs")),
        Some(PathBuf::from("/home/user/project/src/main.rs"))
    );
}

#[test]
fn percent_escapes_in_uris_are_decoded() {
    assert_eq!(
        uri_to_path(&uri("file:///home/user/My%20Project/a.rs")),
        Some(PathBuf::from("/home/user/My Project/a.rs"))
    );
}

#[test]
fn paths_round_trip_through_uris() {
    for p in [
        "/home/user/a.rs",
        "/tmp/with space/b.rs",
        "/tmp/ünïcødé/c.rs",
    ] {
        let u = path_to_uri(Path::new(p)).unwrap();
        assert!(u.as_str().starts_with("file:///"), "{}", u.as_str());
        assert_eq!(uri_to_path(&u), Some(PathBuf::from(p)));
    }
}

#[test]
fn the_bridge_keeps_a_non_file_uri_as_written() {
    // A server may name a buffer by another scheme; the bridge shows it as is.
    assert_eq!(
        uri_path(&uri("untitled:Untitled-1")),
        PathBuf::from("untitled:Untitled-1")
    );
    assert_eq!(
        uri_path(&uri("file:///tmp/x.rs")),
        PathBuf::from("/tmp/x.rs")
    );
}

// ── Folding ──────────────────────────────────────────────────────────────────

#[test]
fn braces_on_different_lines_make_fold_ranges() {
    let text = "fn main() {\n    if x {\n        y();\n    }\n}\n";
    assert_eq!(detect_fold_ranges(text), vec![(0, 4), (1, 3)]);
}

#[test]
fn braces_on_one_line_do_not_fold() {
    assert!(detect_fold_ranges("fn f() { 1 }\n").is_empty());
}

#[test]
fn braces_in_strings_and_comments_are_ignored() {
    let text = "fn f() {\n    let s = \"{\";\n    // } not this one\n    let c = '}';\n}\n";
    assert_eq!(detect_fold_ranges(text), vec![(0, 4)]);
}

#[test]
fn a_rust_lifetime_does_not_hide_the_brace_after_it() {
    let text = "fn get<'a>(x: &'a str) -> &'a str {\n    x\n}\n";
    assert_eq!(detect_fold_ranges(text), vec![(0, 2)]);
    let text = "fn f(x: &'a str) {\n    x\n}\n";
    assert_eq!(detect_fold_ranges(text), vec![(0, 2)]);
}

#[test]
fn a_folded_range_hides_the_lines_after_its_first() {
    let ranges = vec![(2, 6)];
    let folded: HashSet<usize> = [2].into_iter().collect();
    assert!(
        !fold_hides_line(&ranges, &folded, 2),
        "the first line stays visible"
    );
    assert!(fold_hides_line(&ranges, &folded, 3));
    assert!(
        fold_hides_line(&ranges, &folded, 6),
        "the closing line is hidden"
    );
    assert!(!fold_hides_line(&ranges, &folded, 7));
    assert!(!fold_hides_line(&ranges, &folded, 1));
}

#[test]
fn an_unfolded_range_hides_nothing() {
    let ranges = vec![(2, 6)];
    assert!(!fold_hides_line(&ranges, &HashSet::new(), 4));
}

#[test]
fn nested_folds_hide_by_whichever_is_folded() {
    let ranges = vec![(0, 10), (2, 5)];
    let inner: HashSet<usize> = [2].into_iter().collect();
    assert!(fold_hides_line(&ranges, &inner, 4));
    assert!(!fold_hides_line(&ranges, &inner, 7));
    let outer: HashSet<usize> = [0].into_iter().collect();
    assert!(fold_hides_line(&ranges, &outer, 7));
}

// ── Bridge commands ──────────────────────────────────────────────────────────

/// Every command the editor can send the bridge. The match has no wildcard,
/// so adding a variant fails to compile here until it is listed and tested.
fn command_name(cmd: &LspCommand) -> &'static str {
    match cmd {
        LspCommand::OpenFile { .. } => "OpenFile",
        LspCommand::ChangeFile { .. } => "ChangeFile",
        LspCommand::RequestCompletions { .. } => "RequestCompletions",
        LspCommand::RequestDefinition { .. } => "RequestDefinition",
        LspCommand::RequestHover { .. } => "RequestHover",
        LspCommand::RequestSignatureHelp { .. } => "RequestSignatureHelp",
        LspCommand::RequestReferences { .. } => "RequestReferences",
        LspCommand::RequestCodeActions { .. } => "RequestCodeActions",
        LspCommand::RequestRename { .. } => "RequestRename",
        LspCommand::RequestDocumentSymbols { .. } => "RequestDocumentSymbols",
        LspCommand::SaveFile { .. } => "SaveFile",
        LspCommand::RequestWorkspaceSymbols { .. } => "RequestWorkspaceSymbols",
        LspCommand::RequestPeekDefinition { .. } => "RequestPeekDefinition",
        LspCommand::RequestCodeLens { .. } => "RequestCodeLens",
        LspCommand::RequestImplementation { .. } => "RequestImplementation",
        LspCommand::RequestFoldingRanges { .. } => "RequestFoldingRanges",
        LspCommand::OrganizeImports { .. } => "OrganizeImports",
        LspCommand::RequestInlayHints { .. } => "RequestInlayHints",
        LspCommand::Shutdown => "Shutdown",
    }
}

#[test]
fn bridge_commands_are_all_known() {
    let p = PathBuf::from("/tmp/x.rs");
    assert_eq!(command_name(&LspCommand::Shutdown), "Shutdown");
    assert_eq!(
        command_name(&LspCommand::OrganizeImports { path: p.clone() }),
        "OrganizeImports"
    );
    assert_eq!(
        command_name(&LspCommand::RequestInlayHints {
            path: p,
            start_line: 0,
            end_line: 10
        }),
        "RequestInlayHints"
    );
}
