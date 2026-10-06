//! C++ `#include` resolution through the shared C resolver (sutra/533).
//! Quoted includes from cpp files resolve like C's; includes cross the c/cpp
//! language boundary in mixed workspaces; angle-bracket std headers stay
//! unresolved externals.

use std::path::Path;
use std::sync::atomic::AtomicBool;

use sutra::config::Config;
use sutra::db::Db;
use sutra::parser::adapter::LanguageRegistry;
use sutra::pipeline;
use sutra::workspace::WorkspaceEntry;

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
    fn new(files: &[(&str, &str)]) -> Self {
        let root = tempfile::tempdir().unwrap();
        for (path, body) in files {
            let full = root.path().join(path);
            std::fs::create_dir_all(full.parent().unwrap()).unwrap();
            std::fs::write(full, body).unwrap();
        }
        let db_dir = tempfile::tempdir().unwrap();
        let db = Db::open_unchecked("cpp-includes", db_dir.path()).unwrap();
        Self { root, db_dir, db }
    }

    fn parse(&self, langs: &[&str]) {
        let ws = WorkspaceEntry {
            id: "cpp-includes".to_string(),
            root: self.root.path().to_path_buf(),
            languages: langs.iter().map(|l| l.to_string()).collect(),
            frozen: false,
        };
        let registry = LanguageRegistry::for_languages(&ws.languages);
        let cancel = AtomicBool::new(false);
        pipeline::parse_workspace(
            &ws,
            &self.db,
            &config(self.db_dir.path()),
            &cancel,
            &registry,
        )
        .unwrap();
    }

    fn file_id(&self, path: &str) -> i64 {
        self.db
            .file_by_path(path)
            .unwrap()
            .unwrap_or_else(|| panic!("{path} indexed"))
            .id
    }

    fn language(&self, path: &str) -> String {
        self.db.file_by_path(path).unwrap().unwrap().language
    }

    /// `imported_path → resolved path` for every include in `path`.
    fn includes(&self, path: &str) -> Vec<(String, Option<String>)> {
        let mut out: Vec<(String, Option<String>)> = self
            .db
            .imports_for_file(self.file_id(path))
            .unwrap()
            .into_iter()
            .map(|i| {
                let target = i.resolved_file_id.map(|id| {
                    self.db
                        .all_files()
                        .unwrap()
                        .into_iter()
                        .find(|f| f.id == id)
                        .unwrap()
                        .path
                        .to_string()
                });
                (i.imported_path, target)
            })
            .collect();
        out.sort();
        out
    }
}

const ENGINE_CPP: &str = r#"#include <vector>
#include <memory>
#include "engine.hpp"
#include "detail/impl.ipp"
#include "util.h"
#include "engine/core.hh"

int Engine::run() { return 0; }
"#;

fn cpp_fixture() -> Fixture {
    Fixture::new(&[
        ("src/engine.cpp", ENGINE_CPP),
        ("src/engine.hpp", "class Engine { public: int run(); };\n"),
        ("src/detail/impl.ipp", "inline int helper() { return 1; }\n"),
        ("src/util.h", "int util(void);\n"),
        ("include/engine/core.hh", "struct Core {};\n"),
    ])
}

#[test]
fn cpp_quoted_includes_resolve_and_std_headers_stay_external() {
    let fx = cpp_fixture();
    // `engine/core.hh` is reachable only through the TU's -Iinclude.
    std::fs::write(
        fx.root.path().join("compile_commands.json"),
        serde_json::json!([{
            "directory": fx.root.path().to_str().unwrap(),
            "file": "src/engine.cpp",
            "arguments": ["clang++", "-Iinclude", "-c", "src/engine.cpp"]
        }])
        .to_string(),
    )
    .unwrap();
    fx.parse(&["cpp"]);

    assert_eq!(fx.language("src/engine.cpp"), "cpp");
    assert_eq!(
        fx.includes("src/engine.cpp"),
        vec![
            (
                "\"detail/impl.ipp\"".to_string(),
                Some("src/detail/impl.ipp".to_string())
            ),
            (
                "\"engine.hpp\"".to_string(),
                Some("src/engine.hpp".to_string())
            ),
            (
                "\"engine/core.hh\"".to_string(),
                Some("include/engine/core.hh".to_string())
            ),
            ("\"util.h\"".to_string(), Some("src/util.h".to_string())),
            ("<memory>".to_string(), None),
            ("<vector>".to_string(), None),
        ]
    );

    // The graph sutra_deps reads is non-empty.
    let engine = fx.file_id("src/engine.cpp");
    let edges: Vec<(i64, i64)> = fx
        .db
        .import_edges()
        .unwrap()
        .into_iter()
        .filter(|(from, _)| *from == engine)
        .collect();
    assert_eq!(edges.len(), 4, "{edges:?}");
}

#[test]
fn mixed_workspace_resolves_includes_across_c_and_cpp() {
    // Mixed routing sends `.h` to cpp and `.c` to c, so every C source's
    // header include is a c→cpp edge, and cpp→c occurs via `.c` includes
    // (unity builds). Resolution must span both languages' files.
    let fx = Fixture::new(&[
        ("src/shared.h", "int shared(void);\n"),
        (
            "src/legacy.c",
            "#include \"shared.h\"\nint legacy(void) { return shared(); }\n",
        ),
        (
            "src/app.cpp",
            "#include \"shared.h\"\n#include \"legacy.c\"\nint main() { return legacy(); }\n",
        ),
    ]);
    fx.parse(&["c", "cpp"]);

    assert_eq!(fx.language("src/shared.h"), "cpp");
    assert_eq!(fx.language("src/legacy.c"), "c");
    assert_eq!(fx.language("src/app.cpp"), "cpp");

    // c → cpp-owned header
    assert_eq!(
        fx.includes("src/legacy.c"),
        vec![("\"shared.h\"".to_string(), Some("src/shared.h".to_string()))]
    );
    // cpp → cpp header and cpp → c source
    assert_eq!(
        fx.includes("src/app.cpp"),
        vec![
            ("\"legacy.c\"".to_string(), Some("src/legacy.c".to_string())),
            ("\"shared.h\"".to_string(), Some("src/shared.h".to_string())),
        ]
    );
}
