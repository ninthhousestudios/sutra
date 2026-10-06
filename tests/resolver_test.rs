use sutra::db::SymbolEntry;
use sutra::parser::rust::LOCAL_BINDING_SENTINEL;
use sutra::parser::{ExtractedImport, ExtractedRef, ExtractedSymbol, RefContextKind, SymbolKind};
use sutra::resolver::{self, ResolutionMethod, resolve_refs};
use sutra::rust_imports::{WorkspaceLayout, WorkspaceMember};

fn resolve(
    file_symbols: &[ExtractedSymbol],
    refs: &[ExtractedRef],
    all_symbols: &[SymbolEntry],
    imports: &[ExtractedImport],
    file_id: i64,
) -> Vec<resolver::ResolvedRef> {
    // "rust" keeps the Python class-as-constructor rule off, so these tests
    // exercise the general resolution path. Not neutral for receiver calls:
    // Rust narrows those to methods (sutra/433).
    resolve_lang(file_symbols, refs, all_symbols, imports, file_id, "rust")
}

fn resolve_lang(
    file_symbols: &[ExtractedSymbol],
    refs: &[ExtractedRef],
    all_symbols: &[SymbolEntry],
    imports: &[ExtractedImport],
    file_id: i64,
    lang: &str,
) -> Vec<resolver::ResolvedRef> {
    let index = resolver::SymbolIndex::build(all_symbols);
    resolve_refs(file_symbols, refs, &index, imports, file_id, lang)
}

fn make_symbol(
    qualified_name: &str,
    short_name: &str,
    kind: SymbolKind,
    start_line: usize,
    end_line: usize,
) -> ExtractedSymbol {
    ExtractedSymbol {
        qualified_name: qualified_name.to_string(),
        short_name: short_name.to_string(),
        kind,
        signature: None,
        signature_hash: None,
        structural_hash: None,
        visibility: None,
        start_line,
        start_col: 0,
        end_line,
        end_col: 0,
        children: vec![],
        parent_symbol_id: None,
        docstring: None,
        cyclomatic: None,
        cognitive: None,
        flags: 0,
        language_attrs: None,
    }
}

fn make_ref(name: &str, line: usize, context_kind: RefContextKind) -> ExtractedRef {
    ExtractedRef {
        name: name.to_string(),
        line,
        col: 0,
        context_kind,
        resolved_local_target: None,
        receiver: None,
        qualifier: None,
    }
}

fn make_import(raw_path: &str, line: usize) -> ExtractedImport {
    ExtractedImport {
        raw_path: raw_path.to_string(),
        line,
        kind: "use",
        alias: None,
        is_test: false,
    }
}

fn sym(id: i64, qn: &str, sn: &str, kind: &str) -> SymbolEntry {
    SymbolEntry {
        id,
        qualified_name: qn.to_string(),
        short_name: sn.to_string(),
        kind: kind.to_string(),
        parent_symbol_id: None,
        file_id: 0,
        declaration_only: false,
        internal_linkage: false,
    }
}

fn sym_in_file(id: i64, qn: &str, sn: &str, kind: &str, file_id: i64) -> SymbolEntry {
    SymbolEntry {
        id,
        qualified_name: qn.to_string(),
        short_name: sn.to_string(),
        kind: kind.to_string(),
        parent_symbol_id: None,
        file_id,
        declaration_only: false,
        internal_linkage: false,
    }
}

/// Test 1: A local binding `let x = 1` and a ref to `x` resolves locally.
#[test]
fn test_resolve_local_binding() {
    let file_symbols = vec![make_symbol("main::x", "x", SymbolKind::Const, 5, 5)];
    let refs = vec![make_ref("x", 10, RefContextKind::Other)];
    let all_symbols = vec![sym(1, "main::x", "x", "const")];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].target_symbol_id, Some(1));
    assert!(resolved[0].unresolved_name.is_none());
}

/// Test 2: Symbol in file A imported by file B, ref in file B resolves via import.
#[test]
fn test_resolve_cross_file() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("Config", 15, RefContextKind::TypeUse)];
    let all_symbols = vec![
        sym(10, "config::Config", "Config", "struct"),
        sym(20, "other::OtherStruct", "OtherStruct", "struct"),
    ];
    let imports = vec![make_import("config::Config", 1)];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].target_symbol_id, Some(10));
    assert!(resolved[0].unresolved_name.is_none());
}

/// Test 3: Two symbols with same short_name in different files — picks the imported one.
#[test]
fn test_resolve_ambiguous() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("Error", 20, RefContextKind::TypeUse)];
    let all_symbols = vec![
        sym(100, "my_errors::Error", "Error", "struct"),
        sym(200, "other_errors::Error", "Error", "struct"),
    ];
    let imports = vec![make_import("my_errors::Error", 1)];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(100),
        "should resolve to the imported Error, not the other one"
    );
}

/// Test 4: Ref to `HashMap` (stdlib) with no matching symbol → unresolved.
#[test]
fn test_unresolved_external() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("HashMap", 30, RefContextKind::TypeUse)];
    let all_symbols = vec![sym(1, "main::main", "main", "function")];
    let imports = vec![make_import("std::collections::HashMap", 1)];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert!(
        resolved[0].target_symbol_id.is_none(),
        "stdlib symbol should be unresolved"
    );
    assert_eq!(
        resolved[0].unresolved_name.as_deref(),
        Some("HashMap"),
        "unresolved_name should be populated"
    );
}

/// Test 5: Inner scope variable shadows outer — resolves to inner (nearest by line).
#[test]
fn test_scope_shadowing() {
    let file_symbols = vec![
        make_symbol("main::x", "x", SymbolKind::Const, 3, 3), // outer
        make_symbol("main::inner::x", "x", SymbolKind::Const, 10, 10), // inner
    ];
    let refs = vec![make_ref("x", 12, RefContextKind::Other)]; // after inner
    let all_symbols = vec![
        sym(1, "main::x", "x", "const"),
        sym(2, "main::inner::x", "x", "const"),
    ];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(2),
        "should resolve to the inner (shadowing) symbol, not the outer"
    );
}

#[test]
fn test_global_unique_match() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("Widget", 5, RefContextKind::TypeUse)];
    let all_symbols = vec![
        sym(42, "ui::Widget", "Widget", "struct"),
        sym(43, "ui::Button", "Button", "struct"),
    ];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].target_symbol_id, Some(42));
    assert!(resolved[0].unresolved_name.is_none());
}

#[test]
fn test_global_ambiguous_shortest_qn() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("Node", 5, RefContextKind::TypeUse)];
    let all_symbols = vec![
        sym(10, "ast::expr::deep::Node", "Node", "struct"),
        sym(20, "ast::Node", "Node", "struct"),
        sym(30, "ast::stmt::Node", "Node", "struct"),
    ];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(20),
        "should pick the symbol with the shortest qualified_name"
    );
}

#[test]
fn test_import_chain_qualified_name() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("Config", 10, RefContextKind::TypeUse)];
    let all_symbols = vec![sym(55, "config::Config", "Config", "struct")];
    let imports = vec![make_import("config::Config", 1)];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(55),
        "import path matches qualified_name exactly"
    );
}

#[test]
fn test_import_prefix_match() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("User", 10, RefContextKind::TypeUse)];
    let all_symbols = vec![sym(77, "models::db::User", "User", "struct")];
    let imports = vec![make_import("models::User", 1)];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(77),
        "import prefix 'models' should match qualified_name 'models::db::User'"
    );
}

#[test]
fn test_multiple_imports_first_match_wins() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("Logger", 20, RefContextKind::TypeUse)];
    let all_symbols = vec![
        sym(11, "logging::Logger", "Logger", "struct"),
        sym(22, "tracing::Logger", "Logger", "struct"),
    ];
    let imports = vec![
        make_import("logging::Logger", 1),
        make_import("tracing::Logger", 2),
    ];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(11),
        "first matching import should win"
    );
}

#[test]
fn test_local_over_import() {
    let file_symbols = vec![make_symbol(
        "local::Config",
        "Config",
        SymbolKind::Struct,
        2,
        10,
    )];
    let refs = vec![make_ref("Config", 8, RefContextKind::TypeUse)];
    let all_symbols = vec![
        sym(1, "local::Config", "Config", "struct"),
        sym(2, "remote::Config", "Config", "struct"),
    ];
    let imports = vec![make_import("remote::Config", 1)];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(1),
        "local symbol should win over imported symbol"
    );
}

#[test]
fn test_dart_package_import() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("MyModel", 15, RefContextKind::TypeUse)];
    let all_symbols = vec![sym(99, "myapp::models::MyModel", "MyModel", "class")];
    let imports = vec![make_import("package:myapp/models.dart", 1)];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(99),
        "dart package import doesn't match via segments, but unique global match resolves it"
    );
}

#[test]
fn test_empty_refs() {
    let file_symbols = vec![make_symbol("mod::Foo", "Foo", SymbolKind::Struct, 1, 5)];
    let refs: Vec<ExtractedRef> = vec![];
    let all_symbols = vec![sym(1, "mod::Foo", "Foo", "struct")];
    let imports = vec![make_import("mod::Foo", 1)];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert!(resolved.is_empty());
}

#[test]
fn test_multiple_refs_mixed_resolution() {
    let file_symbols = vec![make_symbol(
        "app::handler",
        "handler",
        SymbolKind::Function,
        1,
        20,
    )];
    let refs = vec![
        make_ref("handler", 10, RefContextKind::Call),
        make_ref("Config", 12, RefContextKind::TypeUse),
        make_ref("UnknownThing", 14, RefContextKind::Other),
    ];
    let all_symbols = vec![
        sym(1, "app::handler", "handler", "function"),
        sym(2, "config::Config", "Config", "struct"),
    ];
    let imports = vec![make_import("config::Config", 1)];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 3);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(1),
        "local 'handler' should resolve"
    );
    assert_eq!(
        resolved[1].target_symbol_id,
        Some(2),
        "imported 'Config' should resolve"
    );
    assert!(
        resolved[2].target_symbol_id.is_none(),
        "unknown ref should be unresolved"
    );
    assert_eq!(resolved[2].unresolved_name.as_deref(), Some("UnknownThing"));
}

// --- New tests for kind-aware resolution ---

/// TypeUse ref should match struct, not function with the same name.
#[test]
fn test_kind_aware_type_use_prefers_struct() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("Config", 10, RefContextKind::TypeUse)];
    let all_symbols = vec![
        sym(1, "app::Config", "Config", "function"),
        sym(2, "app::types::Config", "Config", "struct"),
    ];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(2),
        "TypeUse should prefer struct over function"
    );
}

/// Call ref should match function, not struct with the same name.
#[test]
fn test_kind_aware_call_prefers_function() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("new_config", 10, RefContextKind::Call)];
    let all_symbols = vec![
        sym(1, "app::new_config", "new_config", "struct"),
        sym(2, "app::factory::new_config", "new_config", "function"),
    ];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(2),
        "Call should prefer function over struct"
    );
}

/// Import-context refs should be skipped (not counted as unresolved).
#[test]
fn test_import_refs_skipped() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("HashMap", 1, RefContextKind::Import)];
    let all_symbols = vec![sym(1, "main::main", "main", "function")];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert!(resolved[0].skipped, "Import refs should be skipped");
    assert!(resolved[0].target_symbol_id.is_none());
    assert_eq!(resolved[0].unresolved_name.as_deref(), Some("HashMap"));
}

/// FieldAccess refs resolve against field/method symbols via kind_compatible.
#[test]
fn test_field_access_resolves_to_method() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("len", 10, RefContextKind::FieldAccess)];
    let all_symbols = vec![sym(1, "vec::len", "len", "method")];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert!(
        !resolved[0].skipped,
        "FieldAccess refs should resolve, not skip"
    );
    assert_eq!(resolved[0].target_symbol_id, Some(1));
}

/// Kind filter fallback: if no kind-compatible match, fall back to any match.
#[test]
fn test_kind_filter_fallback() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("Config", 10, RefContextKind::Call)];
    // Only a struct named Config exists — no callable. Fallback should still resolve.
    let all_symbols = vec![sym(1, "app::Config", "Config", "struct")];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(1),
        "should fall back to struct when no function matches a Call ref"
    );
}

/// Python `C()` is emitted as a Call ref but constructs the class; the
/// language-scoped rule binds it to the in-repo class while keeping the Call
/// context (so `sutra_impact`, which counts callers by `context_kind == "call"`,
/// still counts the construction site).
#[test]
fn test_python_class_call_binds_construction() {
    let file_symbols = vec![make_symbol("mod::C", "C", SymbolKind::Class, 1, 5)];
    let refs = vec![make_ref("C", 10, RefContextKind::Call)];
    let all_symbols = vec![sym(1, "mod::C", "C", "class")];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve_lang(&file_symbols, &refs, &all_symbols, &imports, 0, "python");

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(1),
        "Python C() should bind to class C"
    );
    assert_eq!(
        resolved[0].original.context_kind,
        RefContextKind::Call,
        "construction site keeps Call context so sutra_impact counts it"
    );
}

/// A same-named function takes precedence over the class (function wins; the
/// class is only a fallback when no function/method resolves).
#[test]
fn test_python_call_prefers_function_over_class() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("C", 10, RefContextKind::Call)];
    let all_symbols = vec![
        sym(1, "mod::C", "C", "class"),
        sym(2, "mod::factory::C", "C", "function"),
    ];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve_lang(&file_symbols, &refs, &all_symbols, &imports, 0, "python");

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(2),
        "function C should win over class C for a Call ref"
    );
    assert_eq!(
        resolved[0].original.context_kind,
        RefContextKind::Call,
        "function-bound call stays Call, not Construction"
    );
}

/// Dynamic construction (`gui_class(...)`) stays unresolved — no class/function
/// of that name exists, and the resolver must not fabricate a binding.
#[test]
fn test_python_dynamic_call_unresolved() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("gui_class", 10, RefContextKind::Call)];
    let all_symbols = vec![sym(1, "mod::ChartGUI", "ChartGUI", "class")];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve_lang(&file_symbols, &refs, &all_symbols, &imports, 0, "python");

    assert_eq!(resolved.len(), 1);
    assert!(
        resolved[0].target_symbol_id.is_none(),
        "dynamic gui_class() must stay unresolved"
    );
}

/// The class-as-constructor rule is Python-scoped. With two same-named classes
/// (no callable), the generic unique-symbol fallback cannot fire, so only the
/// Python path resolves the Call ref — proving Rust/Dart/TS are unchanged.
#[test]
fn test_class_call_construction_is_python_scoped() {
    let refs = vec![make_ref("C", 10, RefContextKind::Call)];
    let all_symbols = vec![
        sym_in_file(1, "a::C", "C", "class", 1),
        sym_in_file(2, "b::C", "C", "class", 2),
    ];
    let imports: Vec<ExtractedImport> = vec![];
    // Call site lives in file 0 — neither class's file — so same-file
    // preference can't disambiguate; the unique fallback needs len == 1.

    let py = resolve_lang(&[], &refs, &all_symbols, &imports, 0, "python");
    assert!(
        py[0].target_symbol_id.is_some(),
        "python resolves non-unique class construction to a class"
    );

    let rust = resolve_lang(&[], &refs, &all_symbols, &imports, 0, "rust");
    assert!(
        rust[0].target_symbol_id.is_none(),
        "non-python leaves a non-unique Call->class unresolved (language gate)"
    );
}

/// `Err(e)` is the prelude constructor. An associated `type Err = ..` that is
/// the workspace's only `Err` must not catch it through the kind-agnostic
/// fallback, while a unique tuple struct still binds (sutra/487).
#[test]
fn test_rust_bare_call_never_binds_type_alias() {
    let refs = vec![make_ref("Err", 10, RefContextKind::Call)];
    let alias = vec![sym_in_file(1, "KeyWrapping::Err", "Err", "type_alias", 1)];
    let resolved = resolve(&[], &refs, &alias, &[], 0);
    assert_eq!(resolved[0].target_symbol_id, None, "{resolved:?}");

    let refs = vec![make_ref("Wrapper", 10, RefContextKind::Call)];
    let tuple_struct = vec![sym_in_file(2, "Wrapper", "Wrapper", "struct", 1)];
    let resolved = resolve(&[], &refs, &tuple_struct, &[], 0);
    assert_eq!(resolved[0].target_symbol_id, Some(2));
}

#[test]
fn test_construction_prefers_struct_over_function() {
    let file_symbols = vec![];
    let refs = vec![make_ref("Config", 10, RefContextKind::Construction)];
    let all_symbols = vec![
        sym(1, "Config", "Config", "struct"),
        sym(2, "Config", "Config", "function"),
    ];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(1),
        "Construction ref should resolve to struct, not function"
    );
}

// --- Nested-scope tests (Phase 0: enclosing-scope preference) ---

/// Method in impl vs same-named free function — ref inside the impl should
/// resolve to the impl method, not the free function.
#[test]
fn test_scope_impl_method_over_free_function() {
    // impl Foo (lines 1-20) { fn bar (3-5); fn baz (7-19) { bar(); } }
    // fn bar (22-25)  — free function
    let file_symbols = vec![
        make_symbol("Foo", "Foo", SymbolKind::Struct, 1, 20),
        make_symbol("Foo::bar", "bar", SymbolKind::Function, 3, 5),
        make_symbol("Foo::baz", "baz", SymbolKind::Function, 7, 19),
        make_symbol("bar", "bar", SymbolKind::Function, 22, 25),
    ];
    let refs = vec![make_ref("bar", 10, RefContextKind::Call)];
    let all_symbols = vec![
        sym(1, "Foo", "Foo", "struct"),
        sym(2, "Foo::bar", "bar", "function"),
        sym(3, "Foo::baz", "baz", "function"),
        sym(4, "bar", "bar", "function"),
    ];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(2),
        "ref inside impl Foo should resolve to Foo::bar, not free fn bar"
    );
}

/// Inner fn shadows outer name — ref after the inner definition should
/// resolve to the inner fn.
#[test]
fn test_scope_inner_fn_shadows_outer() {
    // fn outer (1-30) { fn helper (3-8); fn inner (10-28) { fn helper (12-17); helper(); } }
    let file_symbols = vec![
        make_symbol("outer", "outer", SymbolKind::Function, 1, 30),
        make_symbol("outer::helper", "helper", SymbolKind::Function, 3, 8),
        make_symbol("outer::inner", "inner", SymbolKind::Function, 10, 28),
        make_symbol(
            "outer::inner::helper",
            "helper",
            SymbolKind::Function,
            12,
            17,
        ),
    ];
    let refs = vec![make_ref("helper", 20, RefContextKind::Call)];
    let all_symbols = vec![
        sym(1, "outer", "outer", "function"),
        sym(2, "outer::helper", "helper", "function"),
        sym(3, "outer::inner", "inner", "function"),
        sym(4, "outer::inner::helper", "helper", "function"),
    ];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(4),
        "ref inside inner should resolve to inner::helper, not outer::helper"
    );
}

/// Global fallback prefers same-file candidate when multiple files define the
/// same short_name.
#[test]
fn test_global_fallback_same_file_preference() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("process", 10, RefContextKind::Call)];
    let all_symbols = vec![
        sym_in_file(1, "other::process", "process", "function", 99),
        sym_in_file(2, "this::process", "process", "function", 42),
        sym_in_file(3, "third::process", "process", "function", 77),
    ];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 42);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(2),
        "global fallback should prefer the candidate in the same file (file_id=42)"
    );
}

/// Local resolution must bind to the same-file DB row, not the first global
/// match. Regression: duplicate qualified_names across files (e.g. C static
/// functions) would resolve to whichever row appeared first in the DB.
#[test]
fn test_local_binds_to_same_file_row() {
    // Two files both define "helper". The ref is in file 42.
    let file_symbols = vec![make_symbol("helper", "helper", SymbolKind::Function, 5, 10)];
    let refs = vec![make_ref("helper", 8, RefContextKind::Call)];
    let all_symbols = vec![
        sym_in_file(99, "helper", "helper", "function", 77), // other file, appears first
        sym_in_file(42, "helper", "helper", "function", 42), // same file
    ];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 42);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(42),
        "local resolution must bind to the same-file DB row, not the first global match"
    );
}

/// Scope ranking must not drop an enclosing scope that shares the candidate's
/// line range but is a different symbol. Regression: single-line impl + method
/// at the same range caused the impl to be excluded as "self".
#[test]
fn test_scope_same_line_range_different_symbols() {
    // Two single-line symbols at line 5: a struct and a const inside a module (1-10).
    // A ref at line 8 should prefer the const inside the module over an outer const.
    let file_symbols = vec![
        make_symbol("mod_a", "mod_a", SymbolKind::Module, 1, 10),
        make_symbol("mod_a::FOO", "FOO", SymbolKind::Const, 5, 5),
        make_symbol("FOO", "FOO", SymbolKind::Const, 15, 15),
    ];
    let refs = vec![make_ref("FOO", 8, RefContextKind::Other)];
    let all_symbols = vec![
        sym(1, "mod_a", "mod_a", "module"),
        sym(2, "mod_a::FOO", "FOO", "const"),
        sym(3, "FOO", "FOO", "const"),
    ];
    let imports: Vec<ExtractedImport> = vec![];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(2),
        "should prefer mod_a::FOO (inside enclosing module) over top-level FOO"
    );
}

// ---------------------------------------------------------------
// Scope-chain hint tests (Phase A)
// ---------------------------------------------------------------

fn make_ref_with_hint(
    name: &str,
    line: usize,
    context_kind: RefContextKind,
    hint: &str,
) -> ExtractedRef {
    ExtractedRef {
        name: name.to_string(),
        line,
        col: 0,
        context_kind,
        resolved_local_target: Some(hint.to_string()),
        receiver: None,
        qualifier: None,
    }
}

#[test]
fn test_scope_hint_short_circuits_resolution() {
    let file_syms = vec![
        make_symbol("process", "process", SymbolKind::Function, 1, 3),
        make_symbol("Foo::process", "process", SymbolKind::Method, 5, 7),
    ];
    let all_syms = vec![
        sym_in_file(1, "process", "process", "function", 10),
        sym_in_file(2, "Foo::process", "process", "method", 10),
    ];
    // Ref with a scope hint pointing to Foo::process
    let refs = vec![make_ref_with_hint(
        "process",
        6,
        RefContextKind::Call,
        "Foo::process",
    )];
    let resolved = resolve(&file_syms, &refs, &all_syms, &[], 10);
    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(2),
        "scope hint should direct resolution to Foo::process"
    );
    assert_eq!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::ScopeChain)
    );
}

#[test]
fn test_local_binding_hint_suppresses_resolution() {
    let file_syms = vec![make_symbol("config", "config", SymbolKind::Function, 1, 3)];
    let all_syms = vec![sym_in_file(1, "config", "config", "function", 10)];
    let refs = vec![make_ref_with_hint(
        "config",
        6,
        RefContextKind::Call,
        LOCAL_BINDING_SENTINEL,
    )];
    let resolved = resolve(&file_syms, &refs, &all_syms, &[], 10);
    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id, None,
        "local binding sentinel should prevent cross-file resolution"
    );
    assert!(!resolved[0].skipped);
    assert_eq!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::LocalBinding)
    );
}

#[test]
fn test_resolution_method_import() {
    let file_syms = vec![];
    let all_syms = vec![sym(1, "crate::util::process", "process", "function")];
    let imports = vec![make_import("crate::util::process", 1)];
    let refs = vec![make_ref("process", 5, RefContextKind::Call)];
    let resolved = resolve(&file_syms, &refs, &all_syms, &imports, 99);
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].target_symbol_id, Some(1));
    assert_eq!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::Import)
    );
}

#[test]
fn test_resolution_method_global_fallback() {
    let file_syms = vec![];
    let all_syms = vec![sym(1, "other::Widget", "Widget", "struct")];
    let refs = vec![make_ref("Widget", 5, RefContextKind::TypeUse)];
    let resolved = resolve(&file_syms, &refs, &all_syms, &[], 99);
    assert_eq!(resolved.len(), 1);
    assert_eq!(resolved[0].target_symbol_id, Some(1));
    assert_eq!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::GlobalFallback)
    );
}

#[test]
fn test_scope_hint_fallback_when_db_row_missing() {
    // Hint points to a qualified_name that doesn't exist in all_symbols —
    // should fall through to the normal resolution path.
    let file_syms = vec![make_symbol(
        "process",
        "process",
        SymbolKind::Function,
        1,
        3,
    )];
    let all_syms = vec![sym_in_file(1, "process", "process", "function", 10)];
    let refs = vec![make_ref_with_hint(
        "process",
        2,
        RefContextKind::Call,
        "nonexistent::process",
    )];
    let resolved = resolve(&file_syms, &refs, &all_syms, &[], 10);
    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(1),
        "should fall through to normal local resolution"
    );
    assert_eq!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::ScopeChain),
        "local resolution still uses scope_chain method"
    );
}

// ---------------------------------------------------------------------------
// Phase B: type-tracking resolution tests
// ---------------------------------------------------------------------------

fn sym_with_parent(id: i64, qn: &str, sn: &str, kind: &str, parent_id: i64) -> SymbolEntry {
    SymbolEntry {
        id,
        qualified_name: qn.to_string(),
        short_name: sn.to_string(),
        kind: kind.to_string(),
        parent_symbol_id: Some(parent_id),
        file_id: 0,
        declaration_only: false,
        internal_linkage: false,
    }
}

fn make_ref_with_type_tracking(name: &str, line: usize, class_name: &str) -> ExtractedRef {
    use sutra::parser::dart::TYPE_TRACKING_PREFIX;
    ExtractedRef {
        name: name.to_string(),
        line,
        col: 0,
        context_kind: RefContextKind::Call,
        resolved_local_target: Some(format!("{TYPE_TRACKING_PREFIX}{class_name}")),
        receiver: Some("c".to_string()),
        qualifier: None,
    }
}

/// `final c = Cache(); c.get()` resolves to Cache::get rather than a
/// same-named global function.
#[test]
fn test_type_tracking_resolves_to_class_member_not_global() {
    // Two `get` symbols: a global function and Cache::get (method)
    let all_syms = vec![
        sym(1, "get", "get", "function"),                     // global get
        sym(2, "Cache", "Cache", "class"),                    // the class
        sym_with_parent(3, "Cache::get", "get", "method", 2), // Cache.get
    ];
    let refs = vec![make_ref_with_type_tracking("get", 5, "Cache")];

    let resolved = resolve(&[], &refs, &all_syms, &[], 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(3),
        "should resolve to Cache::get (id=3), not the global get (id=1)"
    );
    assert_eq!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::TypeTracking),
        "resolution method should be TypeTracking"
    );
}

/// When the receiver type is not in all_symbols, fall through to normal
/// resolution (global fallback) without error.
#[test]
fn test_type_tracking_falls_through_when_class_absent() {
    let all_syms = vec![sym(1, "render", "render", "function")];
    let refs = vec![make_ref_with_type_tracking("render", 3, "Widget")];

    // Type-tracking hints come from the Dart parser; under Rust a receiver
    // call is method-only and would never reach the free fn (sutra/433).
    let resolved = resolve_lang(&[], &refs, &all_syms, &[], 0, "dart");

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(1),
        "should fall through to global function when class is absent"
    );
    assert_ne!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::TypeTracking),
        "should NOT be TypeTracking when class was not found"
    );
}

// ---------------------------------------------------------------------------
// Phase C: import alias resolution
// ---------------------------------------------------------------------------

#[test]
fn test_import_alias_resolves_via_alias_name() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("np", 5, RefContextKind::Call)];
    let all_symbols = vec![sym(42, "numpy", "numpy", "function")];
    let imports = vec![ExtractedImport {
        raw_path: "numpy".to_string(),
        line: 1,
        kind: "import",
        alias: Some("np".to_string()),
        is_test: false,
    }];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(42),
        "`np` should resolve to `numpy` via alias"
    );
    assert_eq!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::Import)
    );
}

#[test]
fn test_dot_separated_import_resolves() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("Path", 5, RefContextKind::TypeUse)];
    let all_symbols = vec![sym(42, "pathlib.Path", "Path", "class")];
    let imports = vec![ExtractedImport {
        raw_path: "pathlib.Path".to_string(),
        line: 1,
        kind: "from_import",
        alias: None,
        is_test: false,
    }];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(42),
        "dot-separated Python import should resolve"
    );
}

#[test]
fn test_from_import_alias_resolves() {
    let file_symbols: Vec<ExtractedSymbol> = vec![];
    let refs = vec![make_ref("OD", 5, RefContextKind::Construction)];
    let all_symbols = vec![sym(42, "collections.OrderedDict", "OrderedDict", "class")];
    let imports = vec![ExtractedImport {
        raw_path: "collections.OrderedDict".to_string(),
        line: 1,
        kind: "from_import",
        alias: Some("OD".to_string()),
        is_test: false,
    }];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved.len(), 1);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(42),
        "`OD` should resolve to `OrderedDict` via from-import alias"
    );
}

fn make_receiver_call(name: &str, receiver: &str, line: usize) -> ExtractedRef {
    ExtractedRef {
        receiver: Some(receiver.to_string()),
        ..make_ref(name, line, RefContextKind::Call)
    }
}

/// sutra/433: `baseline.resolve(db)` is method-call syntax. The unqualified
/// free fn `resolve` must not win the shortest-qualified-name tie-break.
#[test]
fn test_rust_receiver_call_prefers_method_over_free_fn() {
    let refs = vec![make_receiver_call("resolve", "baseline", 10)];
    let all_symbols = vec![
        sym(1, "resolve", "resolve", "function"),
        sym(2, "Selector::resolve", "resolve", "method"),
    ];

    let resolved = resolve(&[], &refs, &all_symbols, &[], 0);

    assert_eq!(resolved[0].target_symbol_id, Some(2));
}

/// A Rust receiver call can never dispatch to a free fn: with only a free fn
/// of that name (the method lives in an unindexed crate), stay unresolved —
/// through the local, import, global and last-resort steps alike.
#[test]
fn test_rust_receiver_call_never_binds_free_fn() {
    let file_symbols = vec![make_symbol("push", "push", SymbolKind::Function, 1, 3)];
    let refs = vec![make_receiver_call("push", "v", 10)];
    let all_symbols = vec![sym(1, "push", "push", "function")];
    let imports = vec![make_import("crate::stack::push", 1)];

    let resolved = resolve(&file_symbols, &refs, &all_symbols, &imports, 0);

    assert_eq!(resolved[0].target_symbol_id, None);
    assert_eq!(resolved[0].unresolved_name.as_deref(), Some("push"));
}

/// sutra/513: `v.len()` with one user `len` in the workspace binds by name
/// alone. The receiver is unknown and std has a `len`, so it is name-only:
/// still bound (liveness counts it), never an edge.
#[test]
fn test_rust_std_named_receiver_call_binds_name_only() {
    let refs = vec![make_receiver_call("len", "v", 10)];
    let only_user_len = vec![sym(1, "BitSet::len", "len", "method")];
    let resolved = resolve(&[], &refs, &only_user_len, &[], 0);
    assert_eq!(resolved[0].target_symbol_id, Some(1));
    assert_eq!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::NameOnly)
    );

    // The tie-break and same-file picks among several are by name too.
    let two_lens = vec![
        sym_in_file(1, "BitSet::len", "len", "method", 3),
        sym_in_file(2, "Ring::len", "len", "method", 4),
    ];
    for file_id in [0, 3] {
        let resolved = resolve(&[], &refs, &two_lens, &[], file_id);
        assert_eq!(
            resolved[0].resolution_method,
            Some(ResolutionMethod::NameOnly)
        );
    }
}

/// A user-only method name keeps the global fallback, as does a std name in
/// a bare call or in another language: only a Rust dot-call is narrowed.
#[test]
fn test_name_only_is_rust_std_receiver_calls_only() {
    let all_symbols = vec![
        sym(1, "Db::file_by_path", "file_by_path", "method"),
        sym(2, "BitSet::len", "len", "method"),
    ];
    let user_name = vec![make_receiver_call("file_by_path", "db", 10)];
    let resolved = resolve(&[], &user_name, &all_symbols, &[], 0);
    assert_eq!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::GlobalFallback)
    );

    let bare = vec![make_ref("len", 10, RefContextKind::Call)];
    let resolved = resolve(&[], &bare, &all_symbols, &[], 0);
    assert_eq!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::GlobalFallback)
    );

    let dart = vec![make_receiver_call("len", "v", 10)];
    let resolved = resolve_lang(&[], &dart, &all_symbols, &[], 0, "dart");
    assert_eq!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::GlobalFallback)
    );
}

/// Without a receiver, a Rust call keeps binding free functions.
#[test]
fn test_rust_bare_call_still_binds_free_fn() {
    let refs = vec![make_ref("resolve", 10, RefContextKind::Call)];
    let all_symbols = vec![
        sym(1, "resolve", "resolve", "function"),
        sym(2, "Selector::resolve", "resolve", "method"),
    ];

    let resolved = resolve(&[], &refs, &all_symbols, &[], 0);

    assert_eq!(resolved[0].target_symbol_id, Some(1));
}

/// Dart receiver calls prefer methods but may still reach a top-level fn:
/// `p.fn()` through an import prefix carries a receiver too.
#[test]
fn test_dart_receiver_call_prefers_method_falls_back_to_fn() {
    let refs = vec![make_receiver_call("resolve", "x", 10)];
    let both = vec![
        sym(1, "resolve", "resolve", "function"),
        sym(2, "Selector.resolve", "resolve", "method"),
    ];
    let resolved = resolve_lang(&[], &refs, &both, &[], 0, "dart");
    assert_eq!(resolved[0].target_symbol_id, Some(2));

    let fn_only = vec![sym(1, "resolve", "resolve", "function")];
    let resolved = resolve_lang(&[], &refs, &fn_only, &[], 0, "dart");
    assert_eq!(resolved[0].target_symbol_id, Some(1));
}

// --- sutra/477: path-qualified Rust refs ---

fn make_qualified(name: &str, qualifier: &str, context_kind: RefContextKind) -> ExtractedRef {
    ExtractedRef {
        qualifier: Some(qualifier.to_string()),
        ..make_ref(name, 10, context_kind)
    }
}

fn app_crate() -> WorkspaceLayout {
    WorkspaceLayout {
        root_crate: Some("app".to_string()),
        members: Vec::new(),
    }
}

/// Resolve `refs` written in file `file_id` of a workspace whose files sit at
/// `paths`, with the file's own symbols and imports.
fn resolve_in(
    refs: &[ExtractedRef],
    all_symbols: &[SymbolEntry],
    paths: &[(i64, &str)],
    layout: &WorkspaceLayout,
    file_symbols: &[ExtractedSymbol],
    imports: &[ExtractedImport],
    file_id: i64,
) -> Vec<resolver::ResolvedRef> {
    let index =
        resolver::SymbolIndex::build(all_symbols).with_file_paths(paths.iter().copied(), layout);
    resolve_refs(file_symbols, refs, &index, imports, file_id, "rust")
}

fn resolve_with_paths(
    refs: &[ExtractedRef],
    all_symbols: &[SymbolEntry],
    paths: &[(i64, &str)],
    file_id: i64,
) -> Vec<resolver::ResolvedRef> {
    resolve_in(refs, all_symbols, paths, &app_crate(), &[], &[], file_id)
}

fn targets(resolved: &[resolver::ResolvedRef]) -> Vec<Option<i64>> {
    resolved.iter().map(|r| r.target_symbol_id).collect()
}

/// `tools::calls::handle()` binds the `handle` of the `calls` module, not the
/// first of many same-named fns.
#[test]
fn test_rust_module_qualified_call_binds_that_module() {
    let all = vec![
        sym_in_file(1, "handle", "handle", "function", 1),
        sym_in_file(2, "handle", "handle", "function", 2),
        sym_in_file(3, "handle", "handle", "function", 3),
    ];
    let paths = [
        (1, "src/tools/dead.rs"),
        (2, "src/tools/calls.rs"),
        (3, "src/tools/refs/mod.rs"),
        (8, "src/lib.rs"),
        (9, "src/tools/review.rs"),
    ];
    let refs = vec![make_qualified(
        "handle",
        "tools::calls",
        RefContextKind::Call,
    )];
    let resolved = resolve_with_paths(&refs, &all, &paths, 8);
    assert_eq!(resolved[0].target_symbol_id, Some(2));
    assert_eq!(
        resolved[0].resolution_method,
        Some(ResolutionMethod::QualifiedPath)
    );

    let refs = vec![make_qualified(
        "handle",
        "super::refs",
        RefContextKind::Call,
    )];
    let resolved = resolve_with_paths(&refs, &all, &paths, 9);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(3),
        "mod.rs names its directory"
    );
}

/// Two modules named `calls` under different parents: the full path decides,
/// never the first same-named module.
#[test]
fn test_rust_same_named_modules_do_not_collide() {
    let all = vec![
        sym_in_file(1, "handle", "handle", "function", 1),
        sym_in_file(2, "handle", "handle", "function", 2),
    ];
    let paths = [
        (1, "src/left/calls.rs"),
        (2, "src/right/calls.rs"),
        (8, "src/lib.rs"),
        (9, "src/right/mod.rs"),
    ];
    let refs = vec![
        make_qualified("handle", "crate::right::calls", RefContextKind::Call),
        make_qualified("handle", "left::calls", RefContextKind::Call),
    ];
    let resolved = resolve_with_paths(&refs, &all, &paths, 8);
    assert_eq!(targets(&resolved), vec![Some(2), Some(1)]);

    let refs = vec![make_qualified("handle", "calls", RefContextKind::Call)];
    let resolved = resolve_with_paths(&refs, &all, &paths, 9);
    assert_eq!(
        resolved[0].target_symbol_id,
        Some(2),
        "a relative path starts at the current module"
    );
}

/// `Config::new()` binds the method of that type, generics ignored, including
/// an `impl` block that sits in another module of the crate.
#[test]
fn test_rust_type_qualified_call_binds_that_type() {
    let all = vec![
        sym_in_file(1, "Config", "Config", "struct", 1),
        sym_in_file(2, "Config::new", "new", "method", 1),
        sym_in_file(3, "Engine", "Engine", "struct", 2),
        sym_in_file(4, "Engine::new", "new", "method", 2),
        sym_in_file(5, "Config::build", "build", "method", 2),
        sym_in_file(6, "Annotator", "Annotator", "struct", 3),
        sym_in_file(7, "Annotator<'a>::new", "new", "method", 3),
    ];
    let paths = [
        (1, "src/config.rs"),
        (2, "src/engine.rs"),
        (3, "src/fresh.rs"),
        (9, "src/tools/review.rs"),
    ];
    let refs = vec![
        make_qualified("new", "Config", RefContextKind::Call),
        make_qualified("new", "crate::fresh::Annotator", RefContextKind::Call),
        make_qualified("build", "Config", RefContextKind::Call),
        make_qualified("new", "String", RefContextKind::Call),
    ];
    let imports = vec![make_import("crate::config::Config", 1)];
    let resolved = resolve_in(&refs, &all, &paths, &app_crate(), &[], &imports, 9);
    assert_eq!(
        targets(&resolved),
        vec![Some(2), Some(7), Some(5), None],
        "a prelude type binds nothing"
    );
}

/// A path that leaves the workspace stays unresolved instead of binding a
/// workspace module of the same name.
#[test]
fn test_rust_external_path_stays_unresolved() {
    let all = vec![
        sym_in_file(1, "read_to_string", "read_to_string", "function", 1),
        sym_in_file(2, "read", "read", "function", 1),
    ];
    let paths = [(1, "src/fs.rs"), (9, "src/lib.rs"), (10, "src/tools/io.rs")];
    let refs = vec![
        make_qualified("read_to_string", "std::fs", RefContextKind::Call),
        make_qualified("read", "tokio::fs", RefContextKind::Call),
        make_qualified("read", "::fs", RefContextKind::Call),
    ];
    let resolved = resolve_with_paths(&refs, &all, &paths, 9);
    assert_eq!(targets(&resolved), vec![None, None, None]);

    // `use tokio::fs;` then `fs::read()`: the import leaves the workspace.
    let refs = vec![make_qualified("read", "fs", RefContextKind::Call)];
    let imports = vec![make_import("tokio::fs", 1)];
    let resolved = resolve_in(&refs, &all, &paths, &app_crate(), &[], &imports, 10);
    assert_eq!(resolved[0].target_symbol_id, None);
}

/// `crate::db::helper` where `helper` lives in `db/graph.rs` and is re-exported
/// by `db/mod.rs` (`pub use graph::helper` or `pub use graph::*`).
#[test]
fn test_rust_reexported_child_item_resolves() {
    let refs = vec![make_qualified("helper", "crate::db", RefContextKind::Call)];
    let all = vec![
        sym_in_file(1, "helper", "helper", "function", 1),
        sym_in_file(2, "helper", "helper", "function", 2),
    ];
    let paths = [
        (1, "src/tools/helper.rs"),
        (2, "src/db/graph.rs"),
        (9, "src/lib.rs"),
    ];
    let resolved = resolve_with_paths(&refs, &all, &paths, 9);
    assert_eq!(resolved[0].target_symbol_id, Some(2));
}

/// A workspace crate's name roots a path at that crate's source directory.
#[test]
fn test_rust_crate_qualified_path_binds_crate_root() {
    let refs = vec![make_qualified("open", "chat_store", RefContextKind::Call)];
    let all = vec![
        sym_in_file(1, "open", "open", "function", 1),
        sym_in_file(2, "open", "open", "function", 2),
    ];
    let paths = [
        (1, "server/src/db.rs"),
        (2, "chat-store/src/lib.rs"),
        (9, "server/src/main.rs"),
    ];
    let layout = WorkspaceLayout {
        root_crate: None,
        members: vec![
            WorkspaceMember {
                name: "chat_store".to_string(),
                dir: "chat-store".to_string(),
            },
            WorkspaceMember {
                name: "server".to_string(),
                dir: "server".to_string(),
            },
        ],
    };
    let resolved = resolve_in(&refs, &all, &paths, &layout, &[], &[], 9);
    assert_eq!(resolved[0].target_symbol_id, Some(2));
}

/// `crate::`, `self::` and `super::` start at the crate root, the current
/// module and its parent, not at whatever a bare name would bind. A local
/// binding never shadows a path.
#[test]
fn test_rust_rooted_paths_start_at_their_module() {
    let all = vec![
        sym_in_file(1, "helper", "helper", "function", 1),
        sym_in_file(2, "helper", "helper", "function", 2),
    ];
    let paths = [(1, "src/lib.rs"), (2, "src/child.rs")];
    let mut shadowed = make_qualified("helper", "self", RefContextKind::Call);
    shadowed.resolved_local_target = Some(LOCAL_BINDING_SENTINEL.to_string());
    let refs = vec![
        make_qualified("helper", "crate", RefContextKind::Call),
        make_qualified("helper", "self", RefContextKind::Call),
        make_qualified("helper", "super", RefContextKind::Call),
        make_qualified("helper", "app", RefContextKind::Call),
        shadowed,
    ];
    let resolved = resolve_with_paths(&refs, &all, &paths, 2);
    assert_eq!(
        targets(&resolved),
        vec![Some(1), Some(2), Some(1), Some(1), Some(2)]
    );
}

/// Inside an inline `mod tests { use super::*; }`, `super` is the file's
/// module and glob imports reach its items.
#[test]
fn test_rust_inline_module_paths() {
    let all = vec![
        sym_in_file(1, "helper", "helper", "function", 1),
        sym_in_file(2, "helper", "helper", "function", 2),
        sym_in_file(3, "Config", "Config", "struct", 1),
        sym_in_file(4, "Config::new", "new", "method", 1),
    ];
    let paths = [(1, "src/a.rs"), (2, "src/lib.rs")];
    let file_symbols = vec![make_symbol("tests", "tests", SymbolKind::Module, 5, 20)];
    let imports = vec![make_import("super::*", 6)];
    let mut in_tests = make_qualified("helper", "super", RefContextKind::Call);
    in_tests.line = 10;
    let mut config = make_qualified("new", "Config", RefContextKind::Call);
    config.line = 11;
    let mut top = make_qualified("helper", "super", RefContextKind::Call);
    top.line = 2;
    let resolved = resolve_in(
        &[in_tests, config, top],
        &all,
        &paths,
        &app_crate(),
        &file_symbols,
        &imports,
        1,
    );
    assert_eq!(targets(&resolved), vec![Some(1), Some(4), Some(2)]);
}

/// `pub use routes::shop::catalog;` in lib.rs makes `crate::catalog` a path
/// to a module that has no file there: an anchored path takes the module of
/// that name. An unanchored guess (`catalog::load` with no import) does not.
#[test]
fn test_rust_reexported_module_path() {
    let all = vec![sym_in_file(1, "load", "load", "function", 1)];
    let paths = [
        (1, "src/routes/shop/catalog.rs"),
        (2, "src/main.rs"),
        (3, "src/routes/mod.rs"),
    ];
    let refs = vec![
        make_qualified("load", "app::catalog", RefContextKind::Call),
        make_qualified("load", "crate::catalog", RefContextKind::Call),
        make_qualified("load", "catalog", RefContextKind::Call),
    ];
    let resolved = resolve_with_paths(&refs, &all, &paths, 2);
    assert_eq!(targets(&resolved), vec![Some(1), Some(1), None]);

    // `crate::routes::load` names a module that exists and lacks `load`.
    let refs = vec![make_qualified(
        "load",
        "crate::routes",
        RefContextKind::Call,
    )];
    let all = vec![sym_in_file(1, "load", "load", "function", 1)];
    let paths = [
        (1, "src/other/routes/x.rs"),
        (2, "src/main.rs"),
        (3, "src/routes/mod.rs"),
    ];
    let resolved = resolve_with_paths(&refs, &all, &paths, 2);
    assert_eq!(resolved[0].target_symbol_id, None);
}

/// A re-export reaches a direct child module only: `sutra::constraints` must
/// not bind a `constraints` fn inside `constraints::accepted::tests`.
#[test]
fn test_rust_reexport_is_one_module_deep() {
    let all = vec![sym_in_file(
        1,
        "tests::constraints",
        "constraints",
        "function",
        1,
    )];
    let paths = [(1, "src/constraints/accepted.rs"), (2, "src/main.rs")];
    let refs = vec![make_qualified("constraints", "app", RefContextKind::Read)];
    let resolved = resolve_with_paths(&refs, &all, &paths, 2);
    assert_eq!(resolved[0].target_symbol_id, None);
}

/// Each `tests/*.rs` is its own crate root; `mod common;` there is
/// `tests/common/mod.rs`, and the crate's name reaches its `src/`.
#[test]
fn test_rust_integration_test_crate_paths() {
    let all = vec![
        sym_in_file(1, "backend_pool", "backend_pool", "function", 1),
        sym_in_file(2, "open", "open", "function", 2),
    ];
    let paths = [
        (1, "server/tests/common/mod.rs"),
        (2, "server/src/db.rs"),
        (9, "server/tests/chat_turns.rs"),
    ];
    let layout = WorkspaceLayout {
        root_crate: None,
        members: vec![WorkspaceMember {
            name: "server".to_string(),
            dir: "server".to_string(),
        }],
    };
    let refs = vec![
        make_qualified("backend_pool", "common", RefContextKind::Call),
        make_qualified("open", "server::db", RefContextKind::Call),
        make_qualified("backend_pool", "crate::common", RefContextKind::Call),
    ];
    let imports = vec![make_import("self::common", 1)];
    let resolved = resolve_in(&refs, &all, &paths, &layout, &[], &imports, 9);
    assert_eq!(targets(&resolved), vec![Some(1), Some(2), Some(1)]);
}

/// A trait `impl` for another crate's type may sit in any crate:
/// `impl TryFrom<Row> for chat_store::Message` in the server.
#[test]
fn test_rust_trait_impl_member_in_another_crate() {
    let all = vec![
        sym_in_file(1, "Message", "Message", "struct", 1),
        sym_in_file(2, "Message::try_from", "try_from", "method", 2),
    ];
    let paths = [
        (1, "chat-store/src/rows.rs"),
        (2, "server/src/chat/store.rs"),
    ];
    let layout = WorkspaceLayout {
        root_crate: None,
        members: vec![
            WorkspaceMember {
                name: "chat_store".to_string(),
                dir: "chat-store".to_string(),
            },
            WorkspaceMember {
                name: "server".to_string(),
                dir: "server".to_string(),
            },
        ],
    };
    let refs = vec![make_qualified("try_from", "Message", RefContextKind::Read)];
    let imports = vec![make_import("chat_store::rows::Message", 1)];
    let resolved = resolve_in(&refs, &all, &paths, &layout, &[], &imports, 2);
    assert_eq!(resolved[0].target_symbol_id, Some(2));
}

/// `use crate::db as store;` then `store::open()`.
#[test]
fn test_rust_aliased_import_path() {
    let all = vec![
        sym_in_file(1, "open", "open", "function", 1),
        sym_in_file(2, "open", "open", "function", 2),
    ];
    let paths = [(1, "src/db.rs"), (2, "src/store.rs"), (9, "src/lib.rs")];
    let refs = vec![make_qualified("open", "store", RefContextKind::Call)];
    let imports = vec![ExtractedImport {
        alias: Some("store".to_string()),
        ..make_import("crate::db", 1)
    }];
    let resolved = resolve_in(&refs, &all, &paths, &app_crate(), &[], &imports, 9);
    assert_eq!(resolved[0].target_symbol_id, Some(1));
}

/// A Rust value read binds a const, never a same-named field.
#[test]
fn test_rust_read_binds_const_not_field() {
    let refs = vec![make_ref("LIMIT", 10, RefContextKind::Read)];
    let all = vec![
        sym(1, "Opts::LIMIT", "LIMIT", "field"),
        sym(2, "LIMIT", "LIMIT", "const"),
    ];
    let resolved = resolve(&[], &refs, &all, &[], 0);
    assert_eq!(resolved[0].target_symbol_id, Some(2));
}

/// `impl Trait for Foo` is in scope under `Foo`; a type use of `Foo` must bind
/// the struct (here in another crate), not the impl block.
#[test]
fn test_rust_type_use_hint_skips_impl_block() {
    let refs = vec![make_ref_with_hint(
        "Foo",
        10,
        RefContextKind::TypeUse,
        "Foo",
    )];
    let all = vec![
        sym_in_file(1, "Foo", "Foo", "struct", 2),
        sym_in_file(2, "Foo", "Foo", "impl", 9),
    ];
    let resolved = resolve(&[], &refs, &all, &[], 9);
    assert_eq!(resolved[0].target_symbol_id, Some(1));
}
