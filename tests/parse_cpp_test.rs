//! C++ adapter contract through the public `parse_file` API (sutra/536),
//! plus a pipeline-level fixture: compile_commands-only include resolution,
//! out-of-line definition binding, and `sutra_impact` over the result.

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;

use sutra::config::Config;
use sutra::db::Db;
use sutra::parser::adapter::{LanguageRegistry, default_registry};
use sutra::parser::c::{FLAG_FFI_ENTRY, FLAG_TEST};
use sutra::parser::{
    ExtractedRef, ExtractedSymbol, ParseResult, RefContextKind, SymbolKind, flatten_symbols,
    parse_file,
};
use sutra::pipeline;
use sutra::tools::impact;
use sutra::workspace::WorkspaceEntry;

fn parse(src: &str) -> ParseResult {
    parse_file(src, "cpp", "test.cpp").unwrap()
}

fn sym<'a>(r: &'a ParseResult, qualified: &str) -> &'a ExtractedSymbol {
    let flat = flatten_symbols(&r.symbols);
    flat.iter()
        .copied()
        .find(|s| s.qualified_name == qualified)
        .unwrap_or_else(|| {
            let names: Vec<_> = flat.iter().map(|s| s.qualified_name.clone()).collect();
            panic!("no symbol {qualified}; have {names:?}")
        })
}

fn all<'a>(r: &'a ParseResult, qualified: &str) -> Vec<&'a ExtractedSymbol> {
    flatten_symbols(&r.symbols)
        .into_iter()
        .filter(|s| s.qualified_name == qualified)
        .collect()
}

fn attrs(s: &ExtractedSymbol) -> serde_json::Map<String, serde_json::Value> {
    s.language_attrs
        .as_deref()
        .map(|a| serde_json::from_str(a).unwrap())
        .unwrap_or_default()
}

fn the_ref<'a>(r: &'a ParseResult, name: &str) -> &'a ExtractedRef {
    let found: Vec<_> = r.references.iter().filter(|x| x.name == name).collect();
    assert_eq!(found.len(), 1, "one ref named {name}: {:?}", r.references);
    found[0]
}

// -- Smoke + symbol kinds --

#[test]
fn smoke_cpp_function() {
    let r = parse("int add(int a, int b) { return a + b; }");
    assert!(r.parsed_ok);
    assert_eq!(r.symbols.len(), 1);
    let s = &r.symbols[0];
    assert_eq!(s.kind, SymbolKind::Function);
    assert_eq!(s.qualified_name, "add");
    assert!(
        s.signature
            .as_deref()
            .unwrap()
            .contains("int add(int a, int b)")
    );
    assert!(s.signature_hash.is_some());
}

#[test]
fn class_struct_union_enum_kinds() {
    let r = parse(
        "class A { int x; };\nstruct B { int y; };\nunion U { int i; float f; };\n\
         enum Plain { P1, P2 };\nenum class Scoped : int { S1 };",
    );
    assert_eq!(sym(&r, "A").kind, SymbolKind::Struct);
    assert_eq!(attrs(sym(&r, "A")).get("class_key"), Some(&"class".into()));
    assert_eq!(attrs(sym(&r, "B")).get("class_key"), Some(&"struct".into()));
    assert_eq!(attrs(sym(&r, "U")).get("class_key"), Some(&"union".into()));
    assert_eq!(sym(&r, "Plain").kind, SymbolKind::Enum);
    assert_eq!(attrs(sym(&r, "Plain")).get("is_scoped"), None);
    assert_eq!(sym(&r, "Scoped").kind, SymbolKind::Enum);
    assert_eq!(
        attrs(sym(&r, "Scoped")).get("is_scoped"),
        Some(&true.into())
    );
    assert_eq!(sym(&r, "Scoped::S1").kind, SymbolKind::Const);
    assert_eq!(sym(&r, "Plain::P2").kind, SymbolKind::Const);
    assert_eq!(sym(&r, "A::x").kind, SymbolKind::Field);
}

#[test]
fn namespaces_qualify_names() {
    let r = parse(
        "namespace a { namespace b { int f() { return 0; } } }\nnamespace c::d { void g() {} }",
    );
    assert_eq!(sym(&r, "a").kind, SymbolKind::Module);
    assert_eq!(sym(&r, "a::b").kind, SymbolKind::Module);
    assert_eq!(sym(&r, "a::b::f").short_name, "f");
    assert_eq!(sym(&r, "c::d").short_name, "d");
    assert_eq!(sym(&r, "c::d::g").kind, SymbolKind::Function);
}

#[test]
fn reopened_namespace_emits_a_module_each_time() {
    let r = parse("namespace n { void f() {} }\nnamespace n { void g() {} }");
    assert_eq!(all(&r, "n").len(), 2);
    sym(&r, "n::f");
    sym(&r, "n::g");
}

#[test]
fn methods_in_class_with_declaration_only() {
    let r = parse("class S { public: void decl(); int def() { return 1; } };");
    let decl = sym(&r, "S::decl");
    assert_eq!(decl.kind, SymbolKind::Method);
    assert_eq!(attrs(decl).get("declaration_only"), Some(&true.into()));
    let def = sym(&r, "S::def");
    assert_eq!(def.kind, SymbolKind::Method);
    assert_eq!(attrs(def).get("declaration_only"), None);
    assert_eq!(def.signature.as_deref(), Some("int def()"));
    assert!(sym(&r, "S").children.iter().any(|c| c.short_name == "def"));
}

#[test]
fn out_of_line_definition_attaches_to_class() {
    let r = parse(
        "namespace ns { class Foo { public: void bar(); }; }\n\
         void ns::Foo::bar() { }",
    );
    let defs = all(&r, "ns::Foo::bar");
    assert_eq!(defs.len(), 2, "declaration + definition");
    let def = defs[1];
    assert_eq!(def.kind, SymbolKind::Method);
    assert_eq!(attrs(def).get("out_of_line"), Some(&true.into()));
    assert_eq!(attrs(def).get("declaration_only"), None);
    assert_eq!(attrs(defs[0]).get("declaration_only"), Some(&true.into()));
    // Nothing is left behind at the top level.
    assert!(r.symbols.iter().all(|s| s.kind != SymbolKind::Method));
}

#[test]
fn out_of_line_without_class_in_file_stays_a_method() {
    let r = parse("void Foo::bar() {}");
    let s = sym(&r, "Foo::bar");
    assert_eq!(s.kind, SymbolKind::Method);
    assert_eq!(attrs(s).get("out_of_line"), Some(&true.into()));
}

#[test]
fn ctor_dtor_and_operator_names() {
    let r = parse(
        "class K { public: K(); ~K(); bool operator==(const K&) const; };\nK::K() {}\nK::~K() {}",
    );
    sym(&r, "K::K");
    sym(&r, "K::~K");
    sym(&r, "K::operator==");
    assert_eq!(all(&r, "K::K").len(), 2);
}

#[test]
fn templates_unwrapped() {
    let r = parse(
        "template <typename T> T identity(T v) { return v; }\n\
         template <typename T> class Box { public: T get(); };",
    );
    let f = sym(&r, "identity");
    assert_eq!(f.kind, SymbolKind::Function);
    assert!(
        attrs(f).contains_key("template_params"),
        "{:?}",
        f.language_attrs
    );
    let c = sym(&r, "Box");
    assert_eq!(c.kind, SymbolKind::Struct);
    assert!(attrs(c).contains_key("template_params"));
    sym(&r, "Box::get");
}

#[test]
fn free_functions_overloads_distinct_signatures() {
    let r = parse("int f(int a) { return a; }\nint f(double a) { return 0; }");
    let fs = all(&r, "f");
    assert_eq!(fs.len(), 2);
    assert_ne!(fs[0].signature, fs[1].signature);
    assert_ne!(fs[0].signature_hash, fs[1].signature_hash);
}

#[test]
fn typedef_and_using_alias() {
    let r =
        parse("typedef unsigned long ulong_t;\nusing Id = int;\nnamespace n { using V = long; }");
    assert_eq!(sym(&r, "ulong_t").kind, SymbolKind::TypeAlias);
    assert_eq!(sym(&r, "Id").kind, SymbolKind::TypeAlias);
    assert_eq!(sym(&r, "n::V").kind, SymbolKind::TypeAlias);
}

#[test]
fn macros_and_header_guards() {
    let r = parse(
        "#ifndef FOO_H\n#define FOO_H\n#define MAX(a,b) ((a)>(b)?(a):(b))\n#define SIZE 64\n#endif\nvoid dummy() {}",
    );
    assert_eq!(sym(&r, "MAX").kind, SymbolKind::Macro);
    assert_eq!(sym(&r, "SIZE").kind, SymbolKind::Const);
    assert!(
        flatten_symbols(&r.symbols)
            .iter()
            .all(|s| s.short_name != "FOO_H")
    );
}

#[test]
fn global_variables() {
    let r = parse("int counter = 0;\nconst int LIMIT = 4;");
    assert_eq!(sym(&r, "counter").kind, SymbolKind::Static);
    assert_eq!(sym(&r, "LIMIT").kind, SymbolKind::Const);
}

#[test]
fn export_macro_in_class_head() {
    let r = parse("class LIB_EXPORT Slice { public: int size() const; };");
    assert_eq!(sym(&r, "Slice").kind, SymbolKind::Struct);
    sym(&r, "Slice::size");
}

/// leveldb `env_posix.cc`: an `#if` inside a mem-initializer list splits the
/// constructor, and tree-sitter's recovery mis-shapes it — on the real file
/// the whole namespace became one ERROR node with no symbols. The parser
/// retries with conditional directives blanked (sutra/551).
#[test]
fn conditional_inside_mem_initializer_list() {
    let r = parse(
        "namespace leveldb {
namespace {
class Limiter {
 public:
  Limiter(int max_acquires)
      :
#if !defined(NDEBUG)
        max_acquires_(max_acquires),
#endif  // !defined(NDEBUG)
        acquires_allowed_(max_acquires) {}
  bool Acquire() { return true; }
 private:
  int acquires_allowed_;
};
}  // namespace
class PosixEnv {
 public:
  void Schedule();
};
void PosixEnv::Schedule() {}
}  // namespace leveldb
",
    );
    assert_eq!(
        sym(&r, "leveldb::Limiter::Limiter").kind,
        SymbolKind::Method
    );
    assert_eq!(
        sym(&r, "leveldb::Limiter::acquires_allowed_").kind,
        SymbolKind::Field
    );
    sym(&r, "leveldb::Limiter::Acquire");
    assert_eq!(all(&r, "leveldb::PosixEnv::Schedule").len(), 2);
}

#[test]
fn lambdas_are_not_symbols() {
    let r = parse("void f() { auto l = [](int x) { return x; }; l(1); }");
    assert_eq!(flatten_symbols(&r.symbols).len(), 1);
}

// -- Visibility --

#[test]
fn access_sections() {
    let r = parse(
        "class C { int d; public: int a; protected: int b; private: int c; };\n\
         struct S { int s; private: int t; };",
    );
    assert_eq!(sym(&r, "C::d").visibility.as_deref(), Some("private"));
    assert_eq!(sym(&r, "C::a").visibility.as_deref(), Some("pub"));
    // Visibility is two-valued: protected folds to private, access keeps the detail.
    assert_eq!(sym(&r, "C::b").visibility.as_deref(), Some("private"));
    assert_eq!(
        attrs(sym(&r, "C::b")).get("access"),
        Some(&"protected".into())
    );
    assert_eq!(sym(&r, "C::c").visibility.as_deref(), Some("private"));
    assert_eq!(sym(&r, "S::s").visibility.as_deref(), Some("pub"));
    assert_eq!(sym(&r, "S::t").visibility.as_deref(), Some("private"));
}

#[test]
fn out_of_line_definition_mirrors_declared_access() {
    let r = parse(
        "class C { void hidden(); public: void shown(); };\nvoid C::hidden() {}\nvoid C::shown() {}",
    );
    assert_eq!(
        all(&r, "C::hidden")[1].visibility.as_deref(),
        Some("private")
    );
    assert_eq!(all(&r, "C::shown")[1].visibility.as_deref(), Some("pub"));
}

#[test]
fn static_and_anonymous_namespace_are_private() {
    let r = parse(
        "static int helper() { return 0; }\nint api() { return 1; }\n\
         namespace { int hidden() { return 2; } }",
    );
    assert_eq!(sym(&r, "helper").visibility.as_deref(), Some("private"));
    assert_eq!(sym(&r, "api").visibility.as_deref(), Some("pub"));
    // Anonymous namespace is not a module and adds no qualifier.
    assert_eq!(sym(&r, "hidden").visibility.as_deref(), Some("private"));
    assert!(r.symbols.iter().all(|s| s.kind != SymbolKind::Module));
}

// -- References --

#[test]
fn call_and_qualified_call_refs() {
    let r = parse("void f() { plain(); ns::q(); obj.m(); p->n(); }");
    let plain = the_ref(&r, "plain");
    assert_eq!(plain.context_kind, RefContextKind::Call);
    assert_eq!(plain.qualifier, None);
    let q = the_ref(&r, "q");
    assert_eq!(q.context_kind, RefContextKind::Call);
    assert_eq!(q.qualifier.as_deref(), Some("ns"));
    assert_eq!(the_ref(&r, "m").receiver.as_deref(), Some("obj"));
    assert_eq!(the_ref(&r, "n").receiver.as_deref(), Some("p"));
}

#[test]
fn construction_and_type_use_refs() {
    let r = parse("void f(Widget& w) { auto a = new Heap(1); Braced b{2}; Plain c; }");
    assert_eq!(the_ref(&r, "Widget").context_kind, RefContextKind::TypeUse);
    assert_eq!(
        the_ref(&r, "Heap").context_kind,
        RefContextKind::Construction
    );
    assert_eq!(
        the_ref(&r, "Braced").context_kind,
        RefContextKind::Construction
    );
    assert_eq!(the_ref(&r, "Plain").context_kind, RefContextKind::TypeUse);
}

#[test]
fn field_access_and_base_class_refs() {
    let r = parse("class D : public Base { void f() { this->x = 1; } };");
    assert_eq!(the_ref(&r, "Base").context_kind, RefContextKind::TypeUse);
    let x = the_ref(&r, "x");
    assert_eq!(x.context_kind, RefContextKind::FieldAccess);
    assert_eq!(x.receiver.as_deref(), Some("this"));
}

#[test]
fn definitions_are_not_refs_and_locals_are_marked() {
    let r = parse("void f(int arg) { arg(); global(); }");
    assert!(r.references.iter().all(|x| x.name != "f"));
    assert!(the_ref(&r, "arg").resolved_local_target.is_some());
    assert_eq!(the_ref(&r, "global").resolved_local_target, None);
}

// -- Imports --

#[test]
fn includes_produce_imports() {
    let r = parse("#include \"foo.h\"\n#include <vector>\nvoid f() {}");
    let paths: Vec<&str> = r.imports.iter().map(|i| i.raw_path.as_str()).collect();
    assert_eq!(paths.len(), 2, "{paths:?}");
    assert!(paths.contains(&"\"foo.h\""));
    assert!(paths.contains(&"<vector>"));
}

// -- Complexity --

#[test]
fn complexity_scores() {
    let r = parse(
        "int f(int x) {\n if (x > 0) { return 1; }\n for (int i = 0; i < x; i++) {}\n \
         while (x) { x--; }\n switch (x) { case 0: break; case 1: break; }\n \
         if (x > 0 && x < 10) {}\n return 0;\n}",
    );
    // Same counting as the C adapter's contract (parse_c_test complexity_scores).
    assert_eq!(r.symbols[0].cyclomatic, Some(7));
    assert!(r.symbols[0].cognitive.unwrap() > 0);
}

#[test]
fn cpp_specific_complexity_constructs() {
    let r =
        parse("int f(Vec v) {\n for (auto& e : v) {}\n try { g(); } catch (...) {}\n return 0;\n}");
    // base 1 + range-for + catch
    assert_eq!(r.symbols[0].cyclomatic, Some(3));
}

#[test]
fn declaration_only_methods_have_no_complexity() {
    let r = parse("struct S { void decl(); };");
    assert_eq!(sym(&r, "S::decl").cyclomatic, None);
}

// -- Flags --

#[test]
fn gtest_names_and_flag() {
    let r = parse("TEST(Suite, Name) { int x = 1; }\nTEST_F(Fix, Runs) {}");
    for name in ["Suite.Name", "Fix.Runs"] {
        let s = sym(&r, name);
        assert_eq!(s.kind, SymbolKind::Function);
        assert_ne!(s.flags & FLAG_TEST, 0, "{name}");
    }
    assert_eq!(
        sym(&r, "Suite.Name").signature.as_deref(),
        Some("TEST(Suite, Name)")
    );
}

#[test]
fn hyprtester_style_test_case_without_return_type() {
    let r = parse("TEST_CASE(name) { }\nTEST_CASE(\"does x\", \"[tag]\") {}");
    assert_ne!(sym(&r, "name").flags & FLAG_TEST, 0);
    assert_ne!(sym(&r, "does x").flags & FLAG_TEST, 0);
}

#[test]
fn test_path_flags_every_symbol() {
    let r = parse_file("void helper() {}", "cpp", "tests/helper_test.cpp").unwrap();
    assert_ne!(r.symbols[0].flags & FLAG_TEST, 0);
    let prod = parse_file("void helper() {}", "cpp", "src/helper.cpp").unwrap();
    assert_eq!(prod.symbols[0].flags & FLAG_TEST, 0);
}

#[test]
fn extern_c_flags_ffi_entry() {
    let r = parse(
        "extern \"C\" void single() {}\nextern \"C\" { void block() {} static void hidden() {} }\n\
         extern \"C++\" { void cxx() {} }\nvoid plain() {}",
    );
    assert_ne!(sym(&r, "single").flags & FLAG_FFI_ENTRY, 0);
    assert_ne!(sym(&r, "block").flags & FLAG_FFI_ENTRY, 0);
    for n in ["hidden", "cxx", "plain"] {
        assert_eq!(sym(&r, n).flags & FLAG_FFI_ENTRY, 0, "{n}");
    }
}

#[test]
fn language_attrs_method_specifiers() {
    let r = parse("struct S { virtual void v() = 0; static int s(); void c() const; };");
    assert!(!attrs(sym(&r, "S::v")).is_empty());
    assert!(
        sym(&r, "S::c")
            .signature
            .as_deref()
            .unwrap()
            .contains("const")
    );
}

// -- Adapter registration and routing --

#[test]
fn cpp_adapter_registered() {
    let registry = default_registry();
    let adapter = registry
        .adapter_for_language("cpp")
        .expect("cpp registered");
    assert_eq!(adapter.language_id(), "cpp");
    for ext in [
        "cc", "cpp", "cxx", "c++", "hpp", "hh", "hxx", "h++", "ipp", "tpp", "inl",
    ] {
        assert!(adapter.extensions().contains(&ext), "missing {ext}");
        assert_eq!(
            registry.language_for_path(format!("a.{ext}")),
            Some("cpp"),
            "{ext}"
        );
    }
    for ext in ["cppm", "ixx"] {
        assert!(
            !adapter.extensions().contains(&ext),
            "{ext} must not be indexed"
        );
    }
}

fn route(langs: &[&str], path: &str) -> Option<String> {
    let langs: Vec<String> = langs.iter().map(|l| l.to_string()).collect();
    LanguageRegistry::for_languages(&langs)
        .language_for_path(path)
        .map(str::to_string)
}

#[test]
fn shared_extension_routing() {
    assert_eq!(route(&["c"], "a.h").as_deref(), Some("c"));
    assert_eq!(route(&["c"], "a.c").as_deref(), Some("c"));
    assert_eq!(route(&["cpp"], "a.h").as_deref(), Some("cpp"));
    assert_eq!(route(&["cpp"], "a.c").as_deref(), Some("cpp"));
    assert_eq!(route(&["c", "cpp"], "a.h").as_deref(), Some("cpp"));
    assert_eq!(route(&["c", "cpp"], "a.c").as_deref(), Some("c"));
    // No workspace context: `.h` stays C.
    assert_eq!(default_registry().language_for_path("a.h"), Some("c"));
}

// -- Pipeline: compile_commands include, out-of-line binding, impact --

const WIDGET_H: &str = "#pragma once\nclass Widget {\npublic:\n    int run(int n);\n};\n";
const WIDGET_CPP: &str = "#include \"lib/foo.h\"\n\nint Widget::run(int n) {\n    if (n > 0) { return n; }\n    return 0;\n}\n";
const MAIN_CPP: &str =
    "#include \"lib/foo.h\"\n\nint drive(Widget& w) {\n    return w.run(3);\n}\n";

struct Pipeline {
    db: Db,
    _db_dir: tempfile::TempDir,
    _root: tempfile::TempDir,
}

fn pipeline_fixture() -> Pipeline {
    let root = tempfile::tempdir().unwrap();
    for (path, body) in [
        ("include/lib/foo.h", WIDGET_H),
        ("src/widget.cpp", WIDGET_CPP),
        ("src/main.cpp", MAIN_CPP),
    ] {
        let full = root.path().join(path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, body).unwrap();
    }
    let cc: Vec<_> = ["src/widget.cpp", "src/main.cpp"]
        .iter()
        .map(|f| {
            serde_json::json!({
                "directory": root.path().to_str().unwrap(),
                "file": f,
                "arguments": ["clang++", "-I", "include", "-c", f],
            })
        })
        .collect();
    std::fs::write(
        root.path().join("compile_commands.json"),
        serde_json::Value::Array(cc).to_string(),
    )
    .unwrap();

    let db_dir = tempfile::tempdir().unwrap();
    let ws = WorkspaceEntry {
        id: "cpp-pipeline".to_string(),
        root: root.path().to_path_buf(),
        languages: vec!["cpp".to_string()],
        frozen: false,
    };
    let config = Config {
        db_dir: db_dir.path().to_path_buf(),
        workspaces_path: db_dir.path().join("workspaces.toml"),
        listen_addr: "127.0.0.1:0".to_string(),
        parse_parallelism: 1,
        log_level: "warn".to_string(),
        constraints_idle_timeout_sec: 1800,
        parse_timeout_ms: 5000,
    };
    let db = Db::open_unchecked(&ws.id, db_dir.path()).unwrap();
    let registry = LanguageRegistry::for_languages(&ws.languages);
    pipeline::parse_workspace(&ws, &db, &config, &AtomicBool::new(false), &registry).unwrap();
    Pipeline {
        db,
        _db_dir: db_dir,
        _root: root,
    }
}

#[test]
fn pipeline_resolves_compile_commands_includes() {
    let p = pipeline_fixture();
    let header = p.db.file_by_path("include/lib/foo.h").unwrap().unwrap();
    assert_eq!(header.language, "cpp");
    let edges = p.db.import_edges().unwrap();
    assert!(!edges.is_empty(), "no import edges");
    for src in ["src/widget.cpp", "src/main.cpp"] {
        let id = p.db.file_by_path(src).unwrap().unwrap().id;
        assert!(
            edges.contains(&(id, header.id)),
            "{src} -> foo.h missing: {edges:?}"
        );
    }
}

#[test]
fn pipeline_call_binds_out_of_line_definition() {
    let p = pipeline_fixture();
    let widget_cpp = p.db.file_by_path("src/widget.cpp").unwrap().unwrap();
    let main_cpp = p.db.file_by_path("src/main.cpp").unwrap().unwrap();

    let def =
        p.db.find_symbols_by_file(widget_cpp.id)
            .unwrap()
            .into_iter()
            .find(|s| &*s.qualified_name == "Widget::run")
            .expect("out-of-line definition indexed under the class");
    assert!(def.cyclomatic.is_some(), "definition carries a body");

    let files: HashMap<i64, String> =
        p.db.all_files()
            .unwrap()
            .into_iter()
            .map(|f| (f.id, f.path.to_string()))
            .collect();
    let call =
        p.db.find_refs_in_file(main_cpp.id)
            .unwrap()
            .into_iter()
            .find(|r| r.line == 4 && r.context_kind == "call")
            .expect("w.run call ref");
    let target =
        p.db.symbol_by_id(call.target_symbol_id.expect("call resolved"))
            .unwrap()
            .unwrap();
    assert_eq!(&*target.qualified_name, "Widget::run");
    assert_eq!(
        files[&target.file_id], "src/widget.cpp",
        "binds the definition, not the declaration"
    );
    assert_eq!(target.id, def.id);
}

// `impact::handle` resolves a qualified name through
// `symbol_by_qualified_name`, which must pick the bodied definition of the
// declaration/definition pair: the header declaration has no inbound refs
// because calls bind the definition (sutra/546).
#[test]
fn pipeline_impact_on_out_of_line_method_reports_caller() {
    let p = pipeline_fixture();
    let result = impact::handle(
        &p.db,
        "Widget::run",
        false,
        None,
        std::path::Path::new("test"),
    )
    .unwrap();
    assert_eq!(result["direct_callers"], 1, "{result}");
    assert!(
        result["direct_caller_files"]
            .to_string()
            .contains("src/main.cpp"),
        "{result}"
    );
}
