//! C++ reference resolution (sutra/534): qualified refs bind by namespace and
//! class path, unqualified names search enclosing scopes outward, receiver
//! calls bind only methods, `this->m` binds the enclosing class's member,
//! out-of-line member bodies see their class's members, `Foo(args)` binds the
//! class, and a declaration/definition pair resolves to the definition.

use std::path::Path;
use std::sync::atomic::AtomicBool;

use sutra::config::Config;
use sutra::db::Db;
use sutra::parser::adapter::LanguageRegistry;
use sutra::pipeline;
use sutra::workspace::WorkspaceEntry;

const SHAPE_HPP: &str = r#"#pragma once
namespace geo {
class Shape {
public:
    Shape(int n);
    static Shape make(int n);
    int area() const;
    int scale(int k);
private:
    int helper() const;
    int sides_;
};
}
"#;

const SHAPE_CPP: &str = r#"#include "shape.hpp"
namespace geo {
namespace detail {
int clamp(int v) { return v < 0 ? 0 : v; }
int twice(int v) { return clamp(v) * 2; }
template <typename T> int conv(T v);
template <> int conv<int>(int v) { return clamp(v) + 1; }
}
int clamp(int v) { return detail::clamp(v); }
Shape::Shape(int n) : sides_(n) {}
Shape Shape::make(int n) { return Shape(n); }
int Shape::helper() const { return sides_; }
int Shape::area() const { return helper() * clamp(sides_); }
int Shape::scale(int k) { return this->area() * k; }
}
"#;

const MAIN_CPP: &str = r#"#include <algorithm>
#include "geo/shape.hpp"
int top() { return 0; }
int area() { return 1; }
namespace app {
int max(int a, int b) { return a; }
int run() {
    geo::Shape s = geo::Shape::make(3);
    int a = s.area();
    auto* p = new geo::Shape(4);
    int b = p->scale(2);
    geo::Shape w = geo::Shape(5);
    int c = std::max(a, b);
    return a + b + c + geo::clamp(a) + ::top();
}
}
int main() { return app::run(); }
"#;

fn config(db_dir: &Path) -> Config {
    Config {
        db_dir: db_dir.to_path_buf(),
        workspaces_path: db_dir.join("workspaces.toml"),
        listen_addr: "127.0.0.1:0".to_string(),
        parse_parallelism: 1,
        log_level: "warn".to_string(),
        constraints_idle_timeout_sec: 1800,
        parse_timeout_ms: 5000,
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    db_dir: tempfile::TempDir,
    ws: WorkspaceEntry,
    db: Db,
}

impl Fixture {
    fn parse() -> Self {
        Self::parse_files(&[
            ("src/geo/shape.hpp", SHAPE_HPP),
            ("src/geo/shape.cpp", SHAPE_CPP),
            ("src/main.cpp", MAIN_CPP),
        ])
    }

    fn parse_files(files: &[(&str, &str)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        for (path, body) in files {
            let full = root.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, body).unwrap();
        }
        let db_dir = tempfile::tempdir().unwrap();
        let db = Db::open_unchecked("cpp-resolution", db_dir.path()).unwrap();
        let ws = WorkspaceEntry {
            id: "cpp-resolution".to_string(),
            root: root.path().to_path_buf(),
            languages: vec!["cpp".to_string()],
            frozen: false,
        };
        let registry = LanguageRegistry::for_languages(&ws.languages);
        pipeline::parse_workspace(
            &ws,
            &db,
            &config(db_dir.path()),
            &AtomicBool::new(false),
            &registry,
        )
        .unwrap();
        Self {
            _root: root,
            db_dir,
            ws,
            db,
        }
    }

    /// Rewrite `path` and run the query-path incremental refresh over the drift.
    fn edit_and_refresh(&self, path: &str, body: &str) {
        std::fs::write(self.ws.root.join(path), body).unwrap();
        let (_, drift) =
            sutra::freshness::workspace_drift(&self.db, &self.ws.root, &self.ws.languages);
        let drift = drift.expect("baseline must exist for an incremental refresh");
        let registry = LanguageRegistry::for_languages(&self.ws.languages);
        pipeline::parse_incremental(
            &self.ws,
            &self.db,
            &config(self.db_dir.path()),
            &registry,
            &drift,
        )
        .unwrap();
    }

    /// Every target of the refs to `name` on the first line of `path`
    /// containing `line`, as sorted `(qualified name, file)` pairs.
    fn targets(&self, path: &str, src: &str, line: &str, name: &str) -> Vec<(String, String)> {
        let (row, text) = src
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains(line))
            .unwrap_or_else(|| panic!("no line containing {line:?}"));
        let col = text[text.find(line).unwrap()..].find(name).unwrap() + text.find(line).unwrap();
        let file = self.db.file_by_path(path).unwrap().unwrap();
        let paths: std::collections::HashMap<i64, String> = self
            .db
            .all_files()
            .unwrap()
            .into_iter()
            .map(|f| (f.id, f.path.to_string()))
            .collect();
        let mut out: Vec<(String, String)> = self
            .db
            .find_refs_in_file(file.id)
            .unwrap()
            .into_iter()
            .filter(|r| r.line == row as i64 + 1 && r.col == col as i64)
            .filter_map(|r| {
                let target = self.db.symbol_by_id(r.target_symbol_id?).unwrap().unwrap();
                Some((
                    target.qualified_name.to_string(),
                    paths[&target.file_id].clone(),
                ))
            })
            .collect();
        out.sort();
        out
    }

    /// What the ref to `name` on the first line of `path` containing `line`
    /// binds: the target's qualified name and the path of its file.
    fn target(&self, path: &str, src: &str, line: &str, name: &str) -> Option<(String, String)> {
        let (row, text) = src
            .lines()
            .enumerate()
            .find(|(_, l)| l.contains(line))
            .unwrap_or_else(|| panic!("no line containing {line:?}"));
        let col = text[text.find(line).unwrap()..].find(name).unwrap() + text.find(line).unwrap();
        let file = self.db.file_by_path(path).unwrap().unwrap();
        let r = self
            .db
            .find_refs_in_file(file.id)
            .unwrap()
            .into_iter()
            .find(|r| r.line == row as i64 + 1 && r.col == col as i64)
            .unwrap_or_else(|| panic!("no ref to {name} at {path}:{}:{col}", row + 1));
        let target = self.db.symbol_by_id(r.target_symbol_id?).unwrap().unwrap();
        let target_path = self
            .db
            .all_files()
            .unwrap()
            .into_iter()
            .find(|f| f.id == target.file_id)
            .unwrap()
            .path
            .to_string();
        Some((target.qualified_name.to_string(), target_path))
    }

    /// (resolved, resolvable) over every C++ ref that is not a local binding.
    fn resolution_rate(&self) -> (usize, usize) {
        let mut resolved = 0;
        let mut total = 0;
        for f in self.db.all_files().unwrap() {
            for r in self.db.find_refs_in_file(f.id).unwrap() {
                if r.context_kind == "import" || r.resolved_local_target.is_some() {
                    continue;
                }
                total += 1;
                resolved += usize::from(r.target_symbol_id.is_some());
            }
        }
        (resolved, total)
    }
}

const SHAPE: &str = "src/geo/shape.cpp";
const MAIN: &str = "src/main.cpp";
const HEADER: &str = "src/geo/shape.hpp";

/// One ref and what it must bind: `(file, source, a substring of its line,
/// the name, the target's qualified name and file, or None for unresolved)`.
type Probe = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    Option<(&'static str, &'static str)>,
);

const QUALIFIED: &[Probe] = &[
    // `ns::f` relative to the enclosing namespace: `detail::clamp` inside geo.
    (
        SHAPE,
        SHAPE_CPP,
        "return detail::clamp",
        "clamp",
        Some(("geo::detail::clamp", SHAPE)),
    ),
    // `Foo::make` through a namespace path.
    (
        MAIN,
        MAIN_CPP,
        "geo::Shape::make(3)",
        "make",
        Some(("geo::Shape::make", SHAPE)),
    ),
    (
        MAIN,
        MAIN_CPP,
        "geo::clamp(a)",
        "clamp",
        Some(("geo::clamp", SHAPE)),
    ),
    // `::f` is the global namespace.
    (MAIN, MAIN_CPP, "::top()", "top", Some(("top", MAIN))),
    // A path that leaves the workspace binds nothing, not a same-named
    // workspace function.
    (MAIN, MAIN_CPP, "std::max(a, b)", "max", None),
];

const ENCLOSING_SCOPES: &[Probe] = &[
    // An explicit specialization's body sees its namespace.
    (
        SHAPE,
        SHAPE_CPP,
        "return clamp(v) + 1",
        "clamp",
        Some(("geo::detail::clamp", SHAPE)),
    ),
    // Inside geo::detail, `clamp` is geo::detail::clamp, not geo::clamp.
    (
        SHAPE,
        SHAPE_CPP,
        "return clamp(v) * 2",
        "clamp",
        Some(("geo::detail::clamp", SHAPE)),
    ),
    (
        MAIN,
        MAIN_CPP,
        "return app::run()",
        "run",
        Some(("app::run", MAIN)),
    ),
];

const OUT_OF_LINE_BODIES: &[Probe] = &[
    // `helper` is declared in the header and defined out of line: the call
    // binds the definition (sutra/525).
    (
        SHAPE,
        SHAPE_CPP,
        "return helper() * clamp",
        "helper",
        Some(("geo::Shape::helper", SHAPE)),
    ),
    // Not a member: the search continues outward to the namespace.
    (
        SHAPE,
        SHAPE_CPP,
        "helper() * clamp(sides_)",
        "clamp",
        Some(("geo::clamp", SHAPE)),
    ),
];

const RECEIVER_CALLS: &[Probe] = &[
    // `this->m()` is the enclosing class's member.
    (
        SHAPE,
        SHAPE_CPP,
        "this->area()",
        "area",
        Some(("geo::Shape::area", SHAPE)),
    ),
    // `x.m()` never binds the free function `area`.
    (
        MAIN,
        MAIN_CPP,
        "s.area()",
        "area",
        Some(("geo::Shape::area", SHAPE)),
    ),
    (
        MAIN,
        MAIN_CPP,
        "p->scale(2)",
        "scale",
        Some(("geo::Shape::scale", SHAPE)),
    ),
];

/// `Foo(args)` binds the class, like `new Foo(args)`, not its constructor.
const CONSTRUCTION: &[Probe] = &[
    (
        SHAPE,
        SHAPE_CPP,
        "return Shape(n)",
        "Shape",
        Some(("geo::Shape", HEADER)),
    ),
    (
        MAIN,
        MAIN_CPP,
        "= geo::Shape(5)",
        "Shape",
        Some(("geo::Shape", HEADER)),
    ),
    (
        MAIN,
        MAIN_CPP,
        "new geo::Shape(4)",
        "Shape",
        Some(("geo::Shape", HEADER)),
    ),
];

/// Every probe that binds wrongly, as `(line, expected, actual)`.
fn mismatches(fx: &Fixture, probes: &[Probe]) -> Vec<String> {
    probes
        .iter()
        .filter_map(|&(path, src, line, name, want)| {
            let want = want.map(|(q, p)| (q.to_string(), p.to_string()));
            let got = fx.target(path, src, line, name);
            (got != want).then(|| format!("{line:?}: want {want:?}, got {got:?}"))
        })
        .collect()
}

fn assert_probes(probes: &[Probe]) {
    let wrong = mismatches(&Fixture::parse(), probes);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[test]
fn qualified_refs_bind_by_namespace_and_class_path() {
    assert_probes(QUALIFIED);
}

#[test]
fn unqualified_names_search_enclosing_namespaces_outward() {
    assert_probes(ENCLOSING_SCOPES);
}

#[test]
fn out_of_line_member_bodies_prefer_their_class_members() {
    assert_probes(OUT_OF_LINE_BODIES);
}

#[test]
fn receiver_calls_bind_methods() {
    assert_probes(RECEIVER_CALLS);
}

#[test]
fn class_name_call_binds_the_class() {
    assert_probes(CONSTRUCTION);
}

/// Reports the fixture's bound-ref rate and how many probes bind correctly;
/// the before/after numbers in sutra/534 come from here.
#[test]
fn fixture_resolution_rate() {
    let fx = Fixture::parse();
    let (resolved, total) = fx.resolution_rate();
    let probes: Vec<Probe> = [
        QUALIFIED,
        ENCLOSING_SCOPES,
        OUT_OF_LINE_BODIES,
        RECEIVER_CALLS,
        CONSTRUCTION,
    ]
    .concat();
    let wrong = mismatches(&fx, &probes);
    eprintln!(
        "cpp fixture: {resolved}/{total} refs bound; {}/{} probes correct",
        probes.len() - wrong.len(),
        probes.len()
    );
}

// --- overloads: a call links to every overload (sutra/543) ---------------

const LOG_HPP: &str = r#"#pragma once
void log(int x);
void log(const char* s);
struct S {
    int pick(int i);
    int pick(int i) const;
};
"#;

const LOG_CPP: &str = r#"#include "log.hpp"
void log(int x) {}
int S::pick(int i) { return i; }
int S::pick(int i) const { return i; }
static int helper(int v) { return v; }
int use_helper() { return helper(2); }
"#;

const LOG_TEXT_CPP: &str = r#"#include "log.hpp"
void log(const char* s) {}
static int helper(const char* v) { return 0; }
"#;

const RUN_CPP: &str = r#"#include "log.hpp"
int run(S& s) {
    log(1);
    return s.pick(0);
}
"#;

const LOG: &str = "src/log.cpp";
const LOG_TEXT: &str = "src/log_text.cpp";
const RUN: &str = "src/run.cpp";

fn overload_fixture() -> Fixture {
    Fixture::parse_files(&[
        ("src/log.hpp", LOG_HPP),
        (LOG, LOG_CPP),
        (LOG_TEXT, LOG_TEXT_CPP),
        (RUN, RUN_CPP),
    ])
}

fn pairs(want: &[(&str, &str)]) -> Vec<(String, String)> {
    let mut v: Vec<_> = want
        .iter()
        .map(|&(q, p)| (q.to_string(), p.to_string()))
        .collect();
    v.sort();
    v
}

/// Overloads defined in different files are all targets of the call; their
/// header declarations are not (definitions win, sutra/525).
#[test]
fn call_links_every_overload_definition() {
    let fx = overload_fixture();
    assert_eq!(
        fx.targets(RUN, RUN_CPP, "log(1)", "log"),
        pairs(&[("log", LOG), ("log", LOG_TEXT)])
    );
    assert_eq!(
        fx.targets(RUN, RUN_CPP, "s.pick(0)", "pick"),
        pairs(&[("S::pick", LOG), ("S::pick", LOG)])
    );
}

/// A `static` function in another file is not callable here, so a same-named
/// one there is no overload of the local one.
#[test]
fn internal_linkage_function_elsewhere_is_no_overload() {
    let fx = overload_fixture();
    assert_eq!(
        fx.targets(LOG, LOG_CPP, "return helper(2)", "helper"),
        pairs(&[("helper", LOG)])
    );
}

/// Editing the file holding one overload unbinds only its row; the refresh
/// re-resolves the site once and must not leave the other overload's row
/// duplicated beside the fresh ones.
#[test]
fn incremental_edit_does_not_duplicate_overload_rows() {
    let fx = overload_fixture();
    let want = pairs(&[("log", LOG), ("log", LOG_TEXT)]);
    fx.edit_and_refresh(
        LOG_TEXT,
        "#include \"log.hpp\"\nvoid log(const char* s) { /* edited */ }\n",
    );
    assert_eq!(fx.targets(RUN, RUN_CPP, "log(1)", "log"), want);
    fx.edit_and_refresh(
        LOG,
        &LOG_CPP.replace("void log(int x) {}", "void log(int x) { }"),
    );
    assert_eq!(fx.targets(RUN, RUN_CPP, "log(1)", "log"), want);
}

// --- using-directives and std method names (sutra/544) ---------------------

const UTIL_HPP: &str = r#"#pragma once
namespace util {
int clamp(int v);
struct Buf { int size() const; int fill(int n); };
class Box { public: Box(int n); };
}
"#;

const UTIL_CPP: &str = r#"#include "util.hpp"
namespace util {
int clamp(int v) { return v; }
int Buf::size() const { return 0; }
int Buf::fill(int n) { return n; }
Box::Box(int n) {}
}
namespace other { int max(int a, int b) { return a; } }
namespace inner { int deep() { return 1; } }
namespace outer { int deep() { return 2; } }
"#;

const USE_CPP: &str = r#"#include "util.hpp"
#include <vector>
using namespace util;
int a() { return clamp(1); }
int b() { using std::max; return max(1, 2); }
int c() { using util::Box; auto x = Box(3); return 0; }
int d() { using namespace inner; return deep(); }
int e() { using namespace outer; return deep(); }
int f(Buf& buf, std::vector<int>& v) { return v.size() + buf.fill(2); }
"#;

const UTIL: &str = "src/util.cpp";
const USE: &str = "src/use.cpp";

const USINGS: &[Probe] = &[
    // A file-scope `using namespace` brings its names into every later scope.
    (
        USE,
        USE_CPP,
        "return clamp(1)",
        "clamp",
        Some(("util::clamp", UTIL)),
    ),
    // `using X::f;` says where `f` lives: outside the workspace here, so it
    // binds nothing rather than the workspace's only `max`.
    (USE, USE_CPP, "return max(1, 2)", "max", None),
    // A using-declared class name called constructs the class.
    (
        USE,
        USE_CPP,
        "auto x = Box(3)",
        "Box",
        Some(("util::Box", "src/util.hpp")),
    ),
    // A using in a function body ends with the function.
    (
        USE,
        USE_CPP,
        "inner; return deep()",
        "deep",
        Some(("inner::deep", UTIL)),
    ),
    (
        USE,
        USE_CPP,
        "outer; return deep()",
        "deep",
        Some(("outer::deep", UTIL)),
    ),
    // `v.size()` is most likely `std::vector::size`, not the workspace's only
    // `size`: a name-only binding reads as unresolved.
    (USE, USE_CPP, "v.size()", "size", None),
    (
        USE,
        USE_CPP,
        "buf.fill(2)",
        "fill",
        Some(("util::Buf::fill", UTIL)),
    ),
];

#[test]
fn usings_and_std_method_names() {
    let fx = Fixture::parse_files(&[("src/util.hpp", UTIL_HPP), (UTIL, UTIL_CPP), (USE, USE_CPP)]);
    let wrong = mismatches(&fx, USINGS);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// --- calls through a receiver of unknown type (sutra/547) ------------------

const TABLES_HPP: &str = r#"#pragma once
namespace kv {
class MemTable { public: int Get(int k); int Mem(int k); };
class Version { public: int Get(int k); };
}
"#;

const DB_CPP: &str = r#"#include "tables.hpp"
namespace kv {
class DBImpl {
public:
    int Get(int k);
    int Mem(int k);
    int Probe(int k);
private:
    MemTable* mem_;
    Version* current_;
};
int DBImpl::Get(int k) {
    MemTable* mem = mem_;
    Version* current = current_;
    return mem->Get(k) + current->Get(k) + mem->Mem(k) + this->Probe(k);
}
int DBImpl::Mem(int k) { return 0; }
int DBImpl::Probe(int k) { return 0; }
}
"#;

const DB: &str = "src/db.cpp";

const UNKNOWN_RECEIVERS: &[Probe] = &[
    // Inside `DBImpl::Get`, `mem->Get` is not `DBImpl::Get`: the receiver's
    // type is unknown and three classes have a `Get`, so it binds nothing.
    (DB, DB_CPP, "return mem->Get(k)", "Get", None),
    (DB, DB_CPP, "current->Get(k)", "Get", None),
    // Two classes have `Mem`; the same-file one is not preferred.
    (DB, DB_CPP, "mem->Mem(k)", "Mem", None),
    // `this->m()` still binds the enclosing class's member.
    (
        DB,
        DB_CPP,
        "this->Probe(k)",
        "Probe",
        Some(("kv::DBImpl::Probe", DB)),
    ),
];

#[test]
fn unknown_receiver_calls_skip_same_file_scope() {
    let fx = Fixture::parse_files(&[("src/tables.hpp", TABLES_HPP), (DB, DB_CPP)]);
    let wrong = mismatches(&fx, UNKNOWN_RECEIVERS);
    assert!(wrong.is_empty(), "{wrong:#?}");
}

// --- out-of-line definitions after `using namespace` (sutra/550) ----------

const ANIM_HPP: &str = r#"#pragma once
namespace anim {
class Mgr { public: static Mgr* make(); void tick(); void stop(); };
}
namespace fx { class Mgr { public: void stop(); }; }
"#;

const ANIM_CPP: &str = r#"#include "anim.hpp"
using namespace anim;
Mgr* Mgr::make() { return nullptr; }
void Mgr::tick() { stop(); }
void Mgr::stop() {}
"#;

const BOTH_CPP: &str = r#"#include "anim.hpp"
using namespace anim;
using namespace fx;
void Mgr::stop() {}
"#;

const LOOP_CPP: &str = r#"#include "anim.hpp"
int main() { anim::Mgr::make(); return 0; }
"#;

const ANIM: &str = "src/anim.cpp";
const LOOP: &str = "src/loop.cpp";

impl Fixture {
    /// Qualified names of the symbols in `path`, sorted.
    fn names_in(&self, path: &str) -> Vec<String> {
        let file = self.db.file_by_path(path).unwrap().unwrap();
        let mut names: Vec<String> = self
            .db
            .find_symbols_by_file(file.id)
            .unwrap()
            .into_iter()
            .map(|s| s.qualified_name.to_string())
            .collect();
        names.sort();
        names
    }
}

fn anim_fixture() -> Fixture {
    Fixture::parse_files(&[
        ("src/anim.hpp", ANIM_HPP),
        (ANIM, ANIM_CPP),
        ("src/both.cpp", BOTH_CPP),
        (LOOP, LOOP_CPP),
    ])
}

#[test]
fn out_of_line_definition_takes_the_namespace_of_a_using() {
    let fx = anim_fixture();
    assert_eq!(
        fx.names_in(ANIM),
        ["anim::Mgr::make", "anim::Mgr::stop", "anim::Mgr::tick"]
    );
    // Two `using`s each name a declared `Mgr::stop`: left as written.
    assert_eq!(fx.names_in("src/both.cpp"), ["Mgr::stop"]);
    let want = |q: &str| Some((q.to_string(), ANIM.to_string()));
    assert_eq!(
        fx.target(LOOP, LOOP_CPP, "anim::Mgr::make()", "make"),
        want("anim::Mgr::make")
    );
    assert_eq!(
        fx.target(ANIM, ANIM_CPP, "{ stop(); }", "stop"),
        want("anim::Mgr::stop")
    );
    let def = fx
        .db
        .symbol_by_qualified_name("anim::Mgr::tick")
        .unwrap()
        .unwrap();
    assert!(
        def.language_attrs
            .as_deref()
            .is_some_and(|a| a.contains(r#""requalified_from":"Mgr::tick""#)),
        "{:?}",
        def.language_attrs
    );
}

#[test]
fn header_namespace_change_returns_definitions_to_their_written_name() {
    let fx = anim_fixture();
    assert_eq!(fx.names_in(ANIM)[0], "anim::Mgr::make");
    fx.edit_and_refresh(
        "src/anim.hpp",
        &ANIM_HPP.replace("namespace anim", "namespace motion"),
    );
    assert_eq!(fx.names_in(ANIM), ["Mgr::make", "Mgr::stop", "Mgr::tick"]);
    let def = fx
        .db
        .symbol_by_qualified_name("Mgr::tick")
        .unwrap()
        .unwrap();
    assert!(
        !def.language_attrs
            .as_deref()
            .is_some_and(|a| a.contains("requalified_from")),
        "{:?}",
        def.language_attrs
    );
}

// --- out-of-line free-function definitions (sutra/554) --------------------

const ACTIONS_HPP: &str = r#"#pragma once
namespace cfg::actions { void focus(); void reload(); }
namespace cfg { class Bar { public: void go(); }; }
"#;

const ACTIONS: &str = "src/actions.cpp";

const ACTIONS_CPP: &str = r#"#include "actions.hpp"
void cfg::actions::focus() {}
void cfg::Bar::go() { cfg::actions::focus(); }
using namespace cfg;
void actions::reload() {}
"#;

impl Fixture {
    /// Kind of the symbol `qualified` defined in `path`.
    fn kind_in(&self, path: &str, qualified: &str) -> String {
        let file = self.db.file_by_path(path).unwrap().unwrap();
        self.db
            .find_symbols_by_file(file.id)
            .unwrap()
            .into_iter()
            .find(|s| &*s.qualified_name == qualified)
            .unwrap_or_else(|| panic!("no {qualified} in {path}"))
            .kind
            .to_string()
    }
}

#[test]
fn definition_of_a_namespace_function_prototype_is_a_function() {
    let fx = Fixture::parse_files(&[("src/actions.hpp", ACTIONS_HPP), (ACTIONS, ACTIONS_CPP)]);
    assert_eq!(fx.kind_in(ACTIONS, "cfg::actions::focus"), "function");
    // Paired only after a `using` re-qualifies it.
    assert_eq!(fx.kind_in(ACTIONS, "cfg::actions::reload"), "function");
    assert_eq!(fx.kind_in(ACTIONS, "cfg::Bar::go"), "method");
    assert_eq!(
        fx.target(ACTIONS, ACTIONS_CPP, "{ cfg::actions::focus(); }", "focus"),
        Some(("cfg::actions::focus".to_string(), ACTIONS.to_string()))
    );

    // Without the prototype nothing says `actions` is a namespace.
    fx.edit_and_refresh(
        "src/actions.hpp",
        &ACTIONS_HPP.replace("void focus(); ", ""),
    );
    assert_eq!(fx.kind_in(ACTIONS, "cfg::actions::focus"), "method");
    assert_eq!(fx.kind_in(ACTIONS, "cfg::actions::reload"), "function");
}

/// Bound-ref rate and resolution-method mix on a real C++ tree:
/// `SUTRA_CPP_CORPUS=/path/to/leveldb cargo test --test cpp-resolution-test
/// -- --ignored --nocapture`.
#[test]
#[ignore = "needs a C++ corpus at $SUTRA_CPP_CORPUS"]
fn corpus_resolution_rate() {
    let Ok(corpus) = std::env::var("SUTRA_CPP_CORPUS") else {
        return;
    };
    let db_dir = tempfile::tempdir().unwrap();
    let db = Db::open_unchecked("cpp-corpus", db_dir.path()).unwrap();
    let ws = WorkspaceEntry {
        id: "cpp-corpus".to_string(),
        root: corpus.into(),
        languages: vec!["cpp".to_string()],
        frozen: false,
    };
    let registry = LanguageRegistry::for_languages(&ws.languages);
    pipeline::parse_workspace(
        &ws,
        &db,
        &config(db_dir.path()),
        &AtomicBool::new(false),
        &registry,
    )
    .unwrap();
    let mut resolved = 0;
    let mut total = 0;
    // Bound qualified refs whose target's qualified name ends with the
    // written path: a precision proxy.
    let mut on_path = 0;
    let mut off_path = 0;
    let mut by_kind: std::collections::BTreeMap<(String, bool), usize> = Default::default();
    for f in db.all_files().unwrap() {
        for r in db.find_refs_in_file(f.id).unwrap() {
            if r.context_kind == "import" || r.resolved_local_target.is_some() {
                continue;
            }
            let bound = r.target_symbol_id.is_some();
            if let (Some(q), Some(id)) = (r.qualifier.as_deref(), r.target_symbol_id) {
                let target = db.symbol_by_id(id).unwrap().unwrap();
                let path = format!(
                    "{}::{}",
                    q.trim_start_matches("::"),
                    r.unresolved_name.as_deref().unwrap_or(&target.short_name)
                );
                let qn = format!("::{}", target.qualified_name);
                if qn.ends_with(&format!("::{path}")) {
                    on_path += 1;
                } else {
                    off_path += 1;
                    if off_path <= 20 {
                        eprintln!(
                            "  off path: {}:{} {path} -> {}",
                            f.path, r.line, target.qualified_name
                        );
                    }
                }
            }
            total += 1;
            resolved += usize::from(bound);
            let shape = match (r.qualifier.is_some(), r.receiver.as_deref()) {
                (true, _) => "qualified",
                (false, Some("this")) => "this",
                (false, Some(_)) => "receiver",
                (false, None) => "plain",
            };
            *by_kind
                .entry((format!("{shape}/{}", r.context_kind), bound))
                .or_default() += 1;
        }
    }
    eprintln!("corpus: {resolved}/{total} refs bound");
    eprintln!("  bound qualified refs on their written path: {on_path}, off it: {off_path}");
    for ((kind, bound), n) in by_kind {
        eprintln!(
            "  {kind:<24} {:<10} {n}",
            if bound { "bound" } else { "unbound" }
        );
    }
    // How calls through a receiver other than `this` bind: its type is
    // unknown, so a scope_chain binding here is a same-file name guess
    // (sutra/547).
    let conn = db.conn_for_test();
    let mut stmt = conn
        .prepare(
            "SELECT COALESCE(resolution_method, 'unresolved'), COUNT(*) FROM refs \
             WHERE context_kind = 'call' AND receiver IS NOT NULL AND receiver != 'this' \
             GROUP BY 1 ORDER BY 1",
        )
        .unwrap();
    let methods = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .unwrap();
    eprintln!("  receiver calls by resolution method:");
    for m in methods {
        let (method, n) = m.unwrap();
        eprintln!("    {method:<24} {n}");
    }
}
