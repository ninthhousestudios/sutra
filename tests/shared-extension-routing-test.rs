//! Workspace-aware routing of extensions shared by C and C++ (sutra/532).
//! `.h → [cpp, c]`, `.c → [c, cpp]`: a file goes to the first candidate the
//! workspace declares. Spec: docs/adding-languages.md "Routing shared extensions".

use std::path::Path;
use std::sync::atomic::AtomicBool;

use sutra::config::Config;
use sutra::db::Db;
use sutra::parser::adapter::{LanguageRegistry, default_registry};
use sutra::pipeline;
use sutra::workspace::WorkspaceEntry;

const HEADER: &str = "class Shape {\npublic:\n  virtual double area() const;\n  int sides;\n};\n";
const SOURCE: &str = "int add(int a, int b) { return a + b; }\n";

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
    root: tempfile::TempDir,
    db_dir: tempfile::TempDir,
    db: Db,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("include")).unwrap();
        std::fs::create_dir_all(root.path().join("src")).unwrap();
        std::fs::write(root.path().join("include/shape.h"), HEADER).unwrap();
        std::fs::write(root.path().join("src/add.c"), SOURCE).unwrap();
        let db_dir = tempfile::tempdir().unwrap();
        let db = Db::open_unchecked("routing", db_dir.path()).unwrap();
        Self { root, db_dir, db }
    }

    fn entry(&self, langs: &[&str]) -> WorkspaceEntry {
        WorkspaceEntry {
            id: "routing".to_string(),
            root: self.root.path().to_path_buf(),
            languages: langs.iter().map(|l| l.to_string()).collect(),
            frozen: false,
        }
    }

    fn parse(&self, langs: &[&str]) -> i64 {
        let ws = self.entry(langs);
        let registry = LanguageRegistry::for_languages(&ws.languages);
        let cancel = AtomicBool::new(false);
        pipeline::parse_workspace(
            &ws,
            &self.db,
            &config(self.db_dir.path()),
            &cancel,
            &registry,
        )
        .unwrap()
        .files_parsed
    }

    fn language(&self, path: &str) -> Option<String> {
        self.db.file_by_path(path).unwrap().map(|f| f.language)
    }

    fn symbols(&self, path: &str) -> Vec<(String, String)> {
        let Some(file) = self.db.file_by_path(path).unwrap() else {
            return Vec::new();
        };
        let mut out: Vec<(String, String)> = self
            .db
            .find_symbols_by_file(file.id)
            .unwrap()
            .into_iter()
            .map(|s| (s.qualified_name.to_string(), s.kind.to_string()))
            .collect();
        out.sort();
        out
    }
}

#[test]
fn c_only_workspace_routes_both_to_c() {
    let fx = Fixture::new();
    assert_eq!(fx.parse(&["c"]), 2);
    assert_eq!(fx.language("include/shape.h").as_deref(), Some("c"));
    assert_eq!(fx.language("src/add.c").as_deref(), Some("c"));
}

#[test]
fn c_only_workspace_is_unchanged_from_default_registry() {
    // Pure-C workspaces must index exactly as before routing existed.
    let scoped = Fixture::new();
    scoped.parse(&["c"]);
    let default = Fixture::new();
    let ws = default.entry(&["c"]);
    let cancel = AtomicBool::new(false);
    pipeline::parse_workspace(
        &ws,
        &default.db,
        &config(default.db_dir.path()),
        &cancel,
        &default_registry(),
    )
    .unwrap();
    for path in ["include/shape.h", "src/add.c"] {
        assert_eq!(scoped.language(path), default.language(path), "{path}");
        assert_eq!(scoped.symbols(path), default.symbols(path), "{path}");
    }
}

#[test]
fn cpp_only_workspace_indexes_headers_and_c_sources_as_cpp() {
    let fx = Fixture::new();
    // Before routing a cpp-only workspace walked neither `.h` nor `.c`.
    assert_eq!(fx.parse(&["cpp"]), 2);
    assert_eq!(fx.language("include/shape.h").as_deref(), Some("cpp"));
    assert_eq!(fx.language("src/add.c").as_deref(), Some("cpp"));
    let syms = fx.symbols("include/shape.h");
    assert!(
        syms.iter().any(|(q, k)| q == "Shape" && k == "struct"),
        "class body intact under cpp: {syms:?}"
    );
    assert!(syms.iter().any(|(q, _)| q == "Shape::area"), "{syms:?}");
}

#[test]
fn mixed_workspace_sends_headers_to_cpp_and_c_sources_to_c() {
    let fx = Fixture::new();
    assert_eq!(fx.parse(&["c", "cpp"]), 2);
    assert_eq!(fx.language("include/shape.h").as_deref(), Some("cpp"));
    assert_eq!(fx.language("src/add.c").as_deref(), Some("c"));
}

#[test]
fn adding_cpp_reparses_existing_headers_under_cpp() {
    let fx = Fixture::new();
    fx.parse(&["c"]);
    assert_eq!(fx.language("include/shape.h").as_deref(), Some("c"));

    // Freshness sees the routing change as drift on the header only, though
    // no bytes moved.
    let mixed = fx.entry(&["c", "cpp"]);
    let (_, drift) = sutra::freshness::workspace_drift(&fx.db, &mixed.root, &mixed.languages);
    let drift = drift.expect("baseline exists");
    assert_eq!(drift.changed, vec!["include/shape.h".to_string()]);
    assert!(drift.added.is_empty() && drift.removed.is_empty());

    // The incremental path re-extracts it despite the matching content hash.
    let registry = LanguageRegistry::for_languages(&mixed.languages);
    pipeline::parse_incremental(&mixed, &fx.db, &config(fx.db_dir.path()), &registry, &drift)
        .unwrap();
    assert_eq!(fx.language("include/shape.h").as_deref(), Some("cpp"));
    assert_eq!(fx.language("src/add.c").as_deref(), Some("c"));
    assert!(
        fx.symbols("include/shape.h")
            .iter()
            .any(|(q, _)| q == "Shape::area")
    );
    let (_, drift) = sutra::freshness::workspace_drift(&fx.db, &mixed.root, &mixed.languages);
    assert!(drift.expect("baseline").is_empty(), "clean after reparse");
}

#[test]
fn full_parse_also_heals_a_routing_change() {
    let fx = Fixture::new();
    fx.parse(&["c"]);
    // Only the header switches grammar; the unchanged `.c` keeps its skip.
    assert_eq!(fx.parse(&["c", "cpp"]), 1);
    assert_eq!(fx.language("include/shape.h").as_deref(), Some("cpp"));
    // And back: dropping cpp returns the header to C.
    assert_eq!(fx.parse(&["c"]), 1);
    assert_eq!(fx.language("include/shape.h").as_deref(), Some("c"));
}
