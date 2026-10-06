use sutra::lessons::{AnchorKind, LessonsDb, LessonsSearchParams, MatchContext, StoreLessonParams};
use tempfile::tempdir;

fn setup_lessons_db() -> (tempfile::TempDir, LessonsDb) {
    let dir = tempdir().unwrap();
    let db = LessonsDb::open(dir.path()).unwrap();
    (dir, db)
}

fn symbol_ctx<'a>(name: &'a str, project: Option<&'a str>) -> MatchContext<'a> {
    MatchContext {
        symbol_name: name,
        file_path: None,
        imports: &[],
        project,
        workspace_languages: &[],
    }
}

#[test]
fn store_and_retrieve_by_symbol() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Don't use unwrap_or_default on fallible refreshes",
            anchors: &[(AnchorKind::Symbol, "refresh_index")],
            categories: &["rust"],
            source_task_ids: &["sutra/38"],
            project_origin: Some("sutra"),
        })
        .unwrap();
    assert!(!id.is_empty());

    let lessons = db
        .query_for_context(&symbol_ctx("refresh_index", Some("sutra")))
        .unwrap()
        .lessons;
    assert_eq!(lessons.len(), 1);
    assert_eq!(lessons[0].id, id);
    assert!(lessons[0].text.contains("unwrap_or_default"));
    assert!(!lessons[0].verified);
    assert_eq!(lessons[0].confidence, 0);
    assert_eq!(lessons[0].project_origin.as_deref(), Some("sutra"));
}

#[test]
fn no_match_returns_empty() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Some lesson",
        anchors: &[(AnchorKind::Symbol, "foo_bar")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let lessons = db
        .query_for_context(&symbol_ctx("completely_different", None))
        .unwrap()
        .lessons;
    assert!(lessons.is_empty());
}

#[test]
fn archived_lessons_not_surfaced() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Old lesson",
            anchors: &[(AnchorKind::Symbol, "some_fn")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    {
        let conn = db.conn_for_test();
        conn.execute(
            "UPDATE lessons SET archived = 1 WHERE id = ?1",
            rusqlite::params![id],
        )
        .unwrap();
    }

    let lessons = db
        .query_for_context(&symbol_ctx("some_fn", None))
        .unwrap()
        .lessons;
    assert!(lessons.is_empty());
}

#[test]
fn multiple_anchors_on_one_lesson() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Applies to both",
        anchors: &[(AnchorKind::Symbol, "fn_a"), (AnchorKind::Symbol, "fn_b")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    assert_eq!(
        db.query_for_context(&symbol_ctx("fn_a", None))
            .unwrap()
            .lessons
            .len(),
        1
    );
    assert_eq!(
        db.query_for_context(&symbol_ctx("fn_b", None))
            .unwrap()
            .lessons
            .len(),
        1
    );
    assert_eq!(
        db.query_for_context(&symbol_ctx("fn_c", None))
            .unwrap()
            .lessons
            .len(),
        0
    );
}

#[test]
fn wal_mode_enabled() {
    let (_dir, db) = setup_lessons_db();
    let mode: String = {
        let conn = db.conn_for_test();
        conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap()
    };
    assert_eq!(mode, "wal");
}

#[test]
fn query_updates_last_surfaced() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Check surfacing timestamp",
            anchors: &[(AnchorKind::Symbol, "target_fn")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    {
        let conn = db.conn_for_test();
        let before: Option<String> = conn
            .query_row(
                "SELECT last_surfaced FROM lessons WHERE id = ?1",
                rusqlite::params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(before.is_none());
    }

    let _ = db
        .query_for_context(&symbol_ctx("target_fn", None))
        .unwrap()
        .lessons;

    {
        let conn = db.conn_for_test();
        let after: Option<String> = conn
            .query_row(
                "SELECT last_surfaced FROM lessons WHERE id = ?1",
                rusqlite::params![id],
                |row| row.get(0),
            )
            .unwrap();
        assert!(after.is_some());
    }
}

#[test]
fn source_tasks_persisted_as_citations() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Don't use unwrap_or_default on fallible refreshes",
            anchors: &[(AnchorKind::Symbol, "refresh_index")],
            categories: &[],
            source_task_ids: &["sutra/38", "sutra/119"],
            project_origin: Some("sutra"),
        })
        .unwrap();

    let conn = db.conn_for_test();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM citations WHERE lesson_id = ?1",
            rusqlite::params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 2);

    let task_ids: Vec<String> = {
        let mut stmt = conn
            .prepare("SELECT task_id FROM citations WHERE lesson_id = ?1 ORDER BY task_id")
            .unwrap();
        stmt.query_map(rusqlite::params![id], |row| row.get(0))
            .unwrap()
            .collect::<std::result::Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(task_ids, vec!["sutra/119", "sutra/38"]);
}

#[test]
fn project_scoping_filters_cross_project_lessons() {
    let (_dir, db) = setup_lessons_db();

    db.store(&StoreLessonParams {
        text: "sutra-specific lesson",
        anchors: &[(AnchorKind::Symbol, "init")],
        categories: &[],
        source_task_ids: &[],
        project_origin: Some("sutra"),
    })
    .unwrap();

    db.store(&StoreLessonParams {
        text: "chitta-specific lesson",
        anchors: &[(AnchorKind::Symbol, "init")],
        categories: &[],
        source_task_ids: &[],
        project_origin: Some("chitta"),
    })
    .unwrap();

    db.store(&StoreLessonParams {
        text: "global lesson",
        anchors: &[(AnchorKind::Symbol, "init")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let sutra_lessons = db
        .query_for_context(&symbol_ctx("init", Some("sutra")))
        .unwrap()
        .lessons;
    assert_eq!(sutra_lessons.len(), 2);
    assert!(
        sutra_lessons
            .iter()
            .any(|l| l.text.contains("sutra-specific"))
    );
    assert!(sutra_lessons.iter().any(|l| l.text.contains("global")));
    assert!(
        !sutra_lessons
            .iter()
            .any(|l| l.text.contains("chitta-specific"))
    );

    let chitta_lessons = db
        .query_for_context(&symbol_ctx("init", Some("chitta")))
        .unwrap()
        .lessons;
    assert_eq!(chitta_lessons.len(), 2);
    assert!(
        chitta_lessons
            .iter()
            .any(|l| l.text.contains("chitta-specific"))
    );
    assert!(chitta_lessons.iter().any(|l| l.text.contains("global")));

    let all_lessons = db
        .query_for_context(&symbol_ctx("init", None))
        .unwrap()
        .lessons;
    assert_eq!(all_lessons.len(), 3);
}

// ---------------------------------------------------------------------------
// New: anchor matching tests
// ---------------------------------------------------------------------------

#[test]
fn file_glob_matches_path() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "DB layer lesson",
        anchors: &[(AnchorKind::File, "src/db/*.rs")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let hit = db
        .query_for_context(&MatchContext {
            symbol_name: "irrelevant",
            file_path: Some("src/db/mod.rs"),
            imports: &[],
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert_eq!(hit.len(), 1);
    assert!(hit[0].text.contains("DB layer"));

    let miss = db
        .query_for_context(&MatchContext {
            symbol_name: "irrelevant",
            file_path: Some("src/tools/read.rs"),
            imports: &[],
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert!(miss.is_empty());
}

#[test]
fn import_pattern_matches_imports() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "rusqlite pitfall",
        anchors: &[(AnchorKind::ImportPattern, "rusqlite::*")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let imports_hit = vec!["rusqlite::params", "serde_json::json"];
    let hit = db
        .query_for_context(&MatchContext {
            symbol_name: "irrelevant",
            file_path: None,
            imports: &imports_hit,
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert_eq!(hit.len(), 1);
    assert!(hit[0].text.contains("rusqlite pitfall"));

    let imports_miss = vec!["serde_json::json"];
    let miss = db
        .query_for_context(&MatchContext {
            symbol_name: "irrelevant",
            file_path: None,
            imports: &imports_miss,
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert!(miss.is_empty());
}

#[test]
fn import_pattern_matches_dart_package_imports() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "flutter widget pitfall",
        anchors: &[(AnchorKind::ImportPattern, "flutter::*")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let dart_imports = vec!["package:flutter/material.dart"];
    let hit = db
        .query_for_context(&MatchContext {
            symbol_name: "irrelevant",
            file_path: None,
            imports: &dart_imports,
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert_eq!(
        hit.len(),
        1,
        "flutter::* should match package:flutter/material.dart"
    );

    let miss_imports = vec!["package:provider/provider.dart"];
    let miss = db
        .query_for_context(&MatchContext {
            symbol_name: "irrelevant",
            file_path: None,
            imports: &miss_imports,
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert!(
        miss.is_empty(),
        "flutter::* should not match package:provider/..."
    );
}

#[test]
fn directory_anchor_matches_files_under_dir() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "DB directory lesson",
        anchors: &[(AnchorKind::Directory, "src/db")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let hit = db
        .query_for_context(&MatchContext {
            symbol_name: "irrelevant",
            file_path: Some("src/db/mod.rs"),
            imports: &[],
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert_eq!(hit.len(), 1);

    let miss_other = db
        .query_for_context(&MatchContext {
            symbol_name: "irrelevant",
            file_path: Some("src/tools/read.rs"),
            imports: &[],
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert!(miss_other.is_empty());

    // "src/dba/foo.rs" must NOT match "src/db" — no false prefix
    let miss_prefix = db
        .query_for_context(&MatchContext {
            symbol_name: "irrelevant",
            file_path: Some("src/dba/foo.rs"),
            imports: &[],
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert!(miss_prefix.is_empty());
}

#[test]
fn multi_anchor_or_semantics() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "OR semantics lesson",
        anchors: &[
            (AnchorKind::Symbol, "nonexistent_sym"),
            (AnchorKind::File, "src/*.rs"),
        ],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    // Symbol doesn't match, but file glob does — should still surface
    let hit = db
        .query_for_context(&MatchContext {
            symbol_name: "other_sym",
            file_path: Some("src/main.rs"),
            imports: &[],
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert_eq!(hit.len(), 1);
    assert!(hit[0].text.contains("OR semantics"));
}

#[test]
fn no_false_positives_across_kinds() {
    let (_dir, db) = setup_lessons_db();

    db.store(&StoreLessonParams {
        text: "file-anchored",
        anchors: &[(AnchorKind::File, "src/db/*.rs")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    db.store(&StoreLessonParams {
        text: "import-anchored",
        anchors: &[(AnchorKind::ImportPattern, "tokio::*")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    db.store(&StoreLessonParams {
        text: "dir-anchored",
        anchors: &[(AnchorKind::Directory, "tests")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    // Context that matches none of the above
    let imports = vec!["serde::Serialize"];
    let results = db
        .query_for_context(&MatchContext {
            symbol_name: "unrelated",
            file_path: Some("src/mcp.rs"),
            imports: &imports,
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert!(results.is_empty());
}

#[test]
fn symbol_short_name_match() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Short name lesson",
        anchors: &[(AnchorKind::Symbol, "query_for_context")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    // Query with qualified name should match anchor stored as short name
    let hit = db
        .query_for_context(&symbol_ctx("LessonsDb::query_for_context", None))
        .unwrap()
        .lessons;
    assert_eq!(hit.len(), 1);
    assert!(hit[0].text.contains("Short name"));

    // Direct short name still works
    let direct = db
        .query_for_context(&symbol_ctx("query_for_context", None))
        .unwrap()
        .lessons;
    assert_eq!(direct.len(), 1);
}

#[test]
fn symbol_and_file_deduplicates() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Dedup lesson",
        anchors: &[
            (AnchorKind::Symbol, "my_fn"),
            (AnchorKind::File, "src/*.rs"),
        ],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    // Both symbol and file match — lesson should appear exactly once
    let results = db
        .query_for_context(&MatchContext {
            symbol_name: "my_fn",
            file_path: Some("src/main.rs"),
            imports: &[],
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert_eq!(results.len(), 1);
}

#[test]
fn directory_with_trailing_slash() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Trailing slash lesson",
        anchors: &[(AnchorKind::Directory, "src/db/")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let hit = db
        .query_for_context(&MatchContext {
            symbol_name: "irrelevant",
            file_path: Some("src/db/mod.rs"),
            imports: &[],
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert_eq!(hit.len(), 1);
}

// ---------------------------------------------------------------------------
// FTS5 search tests
// ---------------------------------------------------------------------------

fn search_params<'a>() -> LessonsSearchParams<'a> {
    LessonsSearchParams {
        id: None,
        query: None,
        category: None,
        symbol: None,
        file: None,
        verified: None,
        project: None,
        include_archived: false,
        limit: 50,
    }
}

#[test]
fn fts5_text_search() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Always wrap SQLite mutations in transactions",
        anchors: &[(AnchorKind::Symbol, "store")],
        categories: &["sqlite"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();
    db.store(&StoreLessonParams {
        text: "Rust lifetime errors usually mean a borrow outlives its scope",
        anchors: &[(AnchorKind::Symbol, "parse")],
        categories: &["rust"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let results = db
        .search(&LessonsSearchParams {
            query: Some("SQLite transactions"),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].text.contains("SQLite"));

    let results = db
        .search(&LessonsSearchParams {
            query: Some("lifetime borrow"),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].text.contains("lifetime"));
}

#[test]
fn search_by_id_returns_full_text() {
    // sutra/388: the retrieval path for a compact-surfaced lesson — the caller
    // has the id from sutra_symbol and wants the full text back.
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Wrap SQLite mutations in a transaction. The second sentence adds detail.",
            anchors: &[(AnchorKind::Symbol, "store")],
            categories: &["sqlite"],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    db.store(&StoreLessonParams {
        text: "An unrelated lesson that must not come back.",
        anchors: &[(AnchorKind::Symbol, "other")],
        categories: &["rust"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let results = db
        .search(&LessonsSearchParams {
            id: Some(&id),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 1, "id lookup returns exactly that lesson");
    assert_eq!(results[0].id, id);
    assert!(results[0].text.contains("The second sentence adds detail."));
}

#[test]
fn gist_is_first_sentence_capped() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Keep the recognition set and the matching set derived from one \
                   source. Otherwise unrecognised values fail open and leak everywhere.",
            anchors: &[(AnchorKind::Symbol, "build")],
            categories: &["rust"],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    let results = db
        .search(&LessonsSearchParams {
            id: Some(&id),
            ..search_params()
        })
        .unwrap();
    let gist = results[0].gist();
    assert!(
        gist.starts_with("Keep the recognition set"),
        "gist starts at the beginning of the text: {gist}"
    );
    assert!(
        !gist.contains("fail open"),
        "gist stops at the first sentence, dropping the rest: {gist}"
    );
    assert!(
        gist.chars().count() <= 152,
        "gist is capped near 150 chars (+ ellipsis): {gist}"
    );
}

#[test]
fn query_matches_category_tags_not_only_text() {
    let (_dir, db) = setup_lessons_db();
    // Says nothing about sqlite in its prose — the tag is the only handle.
    let tagged = db
        .store(&StoreLessonParams {
            text: "Bump user_version in the same transaction as the DDL",
            anchors: &[(AnchorKind::Symbol, "migrate")],
            categories: &["sqlite", "golden-testing"],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let results = db
        .search(&LessonsSearchParams {
            query: Some("sqlite migration"),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, tagged);

    // Multi-word tags are reachable per segment.
    let results = db
        .search(&LessonsSearchParams {
            query: Some("golden testing"),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, tagged);
}

#[test]
fn language_tag_is_not_matched_by_the_category_tier() {
    let (_dir, db) = setup_lessons_db();
    // Its only category is the language claim; the prose never says "dart".
    db.store(&StoreLessonParams {
        text: "Prefer cascades when building a widget's child list",
        anchors: &[(AnchorKind::Symbol, "build")],
        categories: &["dart"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    // A query that merely mentions the language must not drag the lesson in
    // via the category tier — language is a scope, not an intent (sutra/331).
    // Every lesson in a Dart workspace carries `lang:dart`, so matching on it
    // is equivalent to "return everything".
    let results = db
        .search(&LessonsSearchParams {
            query: Some("dart"),
            ..search_params()
        })
        .unwrap();
    assert!(
        results.is_empty(),
        "language tag leaked into the category tier: {results:?}"
    );
}

#[test]
fn search_filters_to_an_exact_file_anchor() {
    let (_dir, db) = setup_lessons_db();
    let target = db
        .store(&StoreLessonParams {
            text: "Resolution must fall back to the default ayanamsha",
            anchors: &[(AnchorKind::File, "lib/calc_context.dart")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    db.store(&StoreLessonParams {
        text: "Unrelated lesson anchored to another file",
        anchors: &[(AnchorKind::File, "lib/other.dart")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let results = db
        .search(&LessonsSearchParams {
            file: Some("lib/calc_context.dart"),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, target);
}

#[test]
fn text_matches_rank_above_category_matches_and_are_labelled() {
    let (_dir, db) = setup_lessons_db();
    let by_category = db
        .store(&StoreLessonParams {
            text: "Bump user_version in the same transaction as the DDL",
            anchors: &[(AnchorKind::Symbol, "migrate")],
            categories: &["sqlite"],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    let by_text = db
        .store(&StoreLessonParams {
            text: "sqlite busy_timeout has to be set per connection",
            anchors: &[(AnchorKind::Symbol, "open")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    // Confidence would otherwise float the category-only lesson to the top.
    db.cite(&by_category, None, None).unwrap();
    db.cite(&by_category, None, None).unwrap();

    let results = db
        .search(&LessonsSearchParams {
            query: Some("sqlite"),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].id, by_text);
    assert_eq!(results[1].id, by_category);

    let kinds: Vec<String> = results
        .iter()
        .map(|l| serde_json::to_value(l).unwrap()["match_kind"].to_string())
        .collect();
    assert_eq!(kinds, vec!["\"text\"", "\"category\""]);
}

#[test]
fn category_tier_respects_filters_and_limit() {
    let (_dir, db) = setup_lessons_db();
    for i in 0..3 {
        db.store(&StoreLessonParams {
            text: &format!("Untagged prose {i}"),
            anchors: &[(AnchorKind::Symbol, "irrelevant")],
            categories: &["ffi"],
            source_task_ids: &[],
            project_origin: Some("otherproj"),
        })
        .unwrap();
    }
    let ours = db
        .store(&StoreLessonParams {
            text: "Untagged prose ours",
            anchors: &[(AnchorKind::Symbol, "irrelevant")],
            categories: &["ffi"],
            source_task_ids: &[],
            project_origin: Some("ourproj"),
        })
        .unwrap();

    // Project scoping must apply to the category tier too, not just to text.
    let results = db
        .search(&LessonsSearchParams {
            query: Some("ffi"),
            project: Some("ourproj"),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].id, ours);

    // And the limit bounds the two tiers together.
    let results = db
        .search(&LessonsSearchParams {
            query: Some("ffi"),
            limit: 2,
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 2);
}

#[test]
fn generic_query_words_do_not_pull_in_categories() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Some lesson about nothing in particular",
        anchors: &[(AnchorKind::Symbol, "irrelevant")],
        categories: &["the", "concurrency"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let results = db
        .search(&LessonsSearchParams {
            query: Some("the a of"),
            ..search_params()
        })
        .unwrap();
    assert!(
        results.is_empty(),
        "stopwords and short tokens must not reach the category tier"
    );
}

#[test]
fn every_filter_at_once_binds_correctly_in_both_tiers() {
    // Each tier allocates its own bind slots before the shared filter block,
    // and `verified` adds a condition with no bind — a slot mismatch there
    // binds the wrong value silently rather than erroring, so exercise the
    // fully-loaded combination in both tiers.
    let (_dir, db) = setup_lessons_db();
    let wanted_text = db
        .store(&StoreLessonParams {
            text: "sqlite busy_timeout is per connection",
            anchors: &[(AnchorKind::Symbol, "open_store")],
            categories: &["sqlite"],
            source_task_ids: &[],
            project_origin: Some("ourproj"),
        })
        .unwrap();
    let wanted_category = db
        .store(&StoreLessonParams {
            text: "Nothing in this prose matches the query at all",
            anchors: &[(AnchorKind::Symbol, "open_store")],
            categories: &["sqlite"],
            source_task_ids: &[],
            project_origin: Some("ourproj"),
        })
        .unwrap();
    // Decoys, each differing from the wanted pair in exactly one filtered
    // dimension: wrong project, wrong symbol anchor, wrong category, unverified.
    db.store(&StoreLessonParams {
        text: "sqlite busy_timeout is per connection",
        anchors: &[(AnchorKind::Symbol, "open_store")],
        categories: &["sqlite"],
        source_task_ids: &[],
        project_origin: Some("otherproj"),
    })
    .unwrap();
    db.store(&StoreLessonParams {
        text: "sqlite busy_timeout is per connection",
        anchors: &[(AnchorKind::Symbol, "other_symbol")],
        categories: &["sqlite"],
        source_task_ids: &[],
        project_origin: Some("ourproj"),
    })
    .unwrap();
    db.store(&StoreLessonParams {
        text: "sqlite busy_timeout is per connection",
        anchors: &[(AnchorKind::Symbol, "open_store")],
        categories: &["ffi"],
        source_task_ids: &[],
        project_origin: Some("ourproj"),
    })
    .unwrap();
    let unverified = db
        .store(&StoreLessonParams {
            text: "sqlite busy_timeout is per connection",
            anchors: &[(AnchorKind::Symbol, "open_store")],
            categories: &["sqlite"],
            source_task_ids: &[],
            project_origin: Some("ourproj"),
        })
        .unwrap();

    // Distinct task ids: citations are idempotent per task, so citing twice
    // with the same one leaves confidence at 1 and never crosses the
    // verification threshold.
    for id in [&wanted_text, &wanted_category] {
        db.cite(id, Some("t1"), None).unwrap();
        db.cite(id, Some("t2"), None).unwrap();
    }

    let results = db
        .search(&LessonsSearchParams {
            query: Some("sqlite busy_timeout"),
            category: Some("sqlite"),
            symbol: Some("open_store"),
            verified: Some(true),
            project: Some("ourproj"),
            ..search_params()
        })
        .unwrap();

    let ids: Vec<&str> = results.iter().map(|l| l.id.as_str()).collect();
    assert_eq!(
        ids,
        vec![wanted_text.as_str(), wanted_category.as_str()],
        "every filter must apply to both tiers; {unverified} is the unverified decoy"
    );
}

#[test]
fn fts5_ranking_prefers_better_match() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "A brief note: thread safety matters when writing concurrent code",
        anchors: &[],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();
    db.store(&StoreLessonParams {
        text: "Thread safety for thread pool access",
        anchors: &[],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    // FTS5 uses implicit AND — both docs contain "thread" and "safety"
    let results = db
        .search(&LessonsSearchParams {
            query: Some("thread safety"),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 2);
    // BM25 ranks the shorter doc (higher term density) first
    assert!(results[0].text.contains("thread pool"));
}

#[test]
fn search_filter_by_category() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Rust lesson one",
        anchors: &[],
        categories: &["rust"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();
    db.store(&StoreLessonParams {
        text: "SQLite lesson one",
        anchors: &[],
        categories: &["sqlite"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let results = db
        .search(&LessonsSearchParams {
            category: Some("rust"),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].text.contains("Rust"));
}

#[test]
fn search_filter_by_symbol() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Lesson about store",
        anchors: &[(AnchorKind::Symbol, "store")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();
    db.store(&StoreLessonParams {
        text: "Lesson about parse",
        anchors: &[(AnchorKind::Symbol, "parse")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let results = db
        .search(&LessonsSearchParams {
            symbol: Some("store"),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].text.contains("store"));
}

#[test]
fn search_filter_by_verified() {
    let (_dir, db) = setup_lessons_db();
    let verified_id = db
        .store(&StoreLessonParams {
            text: "Verified lesson",
            anchors: &[],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    db.store(&StoreLessonParams {
        text: "Unverified lesson",
        anchors: &[],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    {
        let conn = db.conn_for_test();
        conn.execute(
            "UPDATE lessons SET verified = 1 WHERE id = ?1",
            rusqlite::params![verified_id],
        )
        .unwrap();
    }

    let results = db
        .search(&LessonsSearchParams {
            verified: Some(true),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].text.contains("Verified"));
}

#[test]
fn search_combined_filters() {
    let (_dir, db) = setup_lessons_db();
    let target_id = db
        .store(&StoreLessonParams {
            text: "Always use WAL mode for SQLite write performance",
            anchors: &[(AnchorKind::Symbol, "open")],
            categories: &["sqlite"],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    db.store(&StoreLessonParams {
        text: "WAL mode helps concurrent readers",
        anchors: &[(AnchorKind::Symbol, "open")],
        categories: &["rust"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();
    db.store(&StoreLessonParams {
        text: "SQLite WAL is default in our codebase",
        anchors: &[(AnchorKind::Symbol, "init")],
        categories: &["sqlite"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    {
        let conn = db.conn_for_test();
        conn.execute(
            "UPDATE lessons SET verified = 1 WHERE id = ?1",
            rusqlite::params![target_id],
        )
        .unwrap();
    }

    // text + category + symbol + verified — only the target lesson matches all four
    let results = db
        .search(&LessonsSearchParams {
            query: Some("WAL"),
            category: Some("sqlite"),
            symbol: Some("open"),
            verified: Some(true),
            ..search_params()
        })
        .unwrap();
    assert_eq!(results.len(), 1);
    assert!(results[0].text.contains("write performance"));
}

#[test]
fn search_empty_results() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Some lesson",
        anchors: &[],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let results = db
        .search(&LessonsSearchParams {
            query: Some("nonexistent xyzzy foobarbaz"),
            ..search_params()
        })
        .unwrap();
    assert!(results.is_empty());
}

#[test]
fn search_no_filters_returns_all() {
    let (_dir, db) = setup_lessons_db();
    for i in 0..3 {
        db.store(&StoreLessonParams {
            text: &format!("Lesson number {i}"),
            anchors: &[],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    }

    let results = db.search(&search_params()).unwrap();
    assert_eq!(results.len(), 3);
}

// ---------------------------------------------------------------------------
// Category filtering tests
// ---------------------------------------------------------------------------

fn lang_ctx<'a>(name: &'a str, workspace_languages: &'a [String]) -> MatchContext<'a> {
    MatchContext {
        symbol_name: name,
        file_path: None,
        imports: &[],
        project: None,
        workspace_languages,
    }
}

#[test]
fn category_filtering_excludes_wrong_language() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Rust borrow checker pitfall",
        anchors: &[(AnchorKind::Symbol, "process")],
        categories: &["rust"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let dart_ws = vec!["dart".to_string()];
    let results = db
        .query_for_context(&lang_ctx("process", &dart_ws))
        .unwrap()
        .lessons;
    assert!(
        results.is_empty(),
        "rust-only lesson should not surface in dart workspace"
    );

    let rust_ws = vec!["rust".to_string()];
    let results = db
        .query_for_context(&lang_ctx("process", &rust_ws))
        .unwrap()
        .lessons;
    assert_eq!(
        results.len(),
        1,
        "rust lesson should surface in rust workspace"
    );
}

#[test]
fn uncategorized_lessons_surface_everywhere() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Universal lesson with no categories",
        anchors: &[(AnchorKind::Symbol, "init")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let dart_ws = vec!["dart".to_string()];
    let results = db
        .query_for_context(&lang_ctx("init", &dart_ws))
        .unwrap()
        .lessons;
    assert_eq!(
        results.len(),
        1,
        "uncategorized lesson should surface in any workspace"
    );

    let rust_ws = vec!["rust".to_string()];
    let results = db
        .query_for_context(&lang_ctx("init", &rust_ws))
        .unwrap()
        .lessons;
    assert_eq!(results.len(), 1);
}

#[test]
fn technology_category_surfaces_in_all_workspaces() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "SQLite WAL mode lesson",
        anchors: &[(AnchorKind::Symbol, "open_db")],
        categories: &["sqlite"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let dart_ws = vec!["dart".to_string()];
    let results = db
        .query_for_context(&lang_ctx("open_db", &dart_ws))
        .unwrap()
        .lessons;
    assert_eq!(
        results.len(),
        1,
        "technology category should surface in any workspace"
    );

    let rust_ws = vec!["rust".to_string()];
    let results = db
        .query_for_context(&lang_ctx("open_db", &rust_ws))
        .unwrap()
        .lessons;
    assert_eq!(results.len(), 1);
}

#[test]
fn mixed_categories_surface_if_any_relevant() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Rust SQLite write discipline",
        anchors: &[(AnchorKind::Symbol, "store")],
        categories: &["rust", "sqlite"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    // dart workspace: lesson has language tag "rust" which doesn't match → filtered out
    let dart_ws = vec!["dart".to_string()];
    let results = db
        .query_for_context(&lang_ctx("store", &dart_ws))
        .unwrap()
        .lessons;
    assert_eq!(
        results.len(),
        0,
        "lesson with non-matching language tag should be filtered even with technology tag"
    );

    // rust workspace: language tag "rust" matches → surfaces
    let rust_ws = vec!["rust".to_string()];
    let results = db
        .query_for_context(&lang_ctx("store", &rust_ws))
        .unwrap()
        .lessons;
    assert_eq!(
        results.len(),
        1,
        "lesson with matching language tag should surface"
    );
}

#[test]
fn empty_workspace_languages_skips_filtering() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Rust-only lesson",
        anchors: &[(AnchorKind::Symbol, "build")],
        categories: &["rust"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    // Empty workspace_languages → no filtering, everything surfaces
    let results = db
        .query_for_context(&lang_ctx("build", &[]))
        .unwrap()
        .lessons;
    assert_eq!(
        results.len(),
        1,
        "empty workspace_languages should skip category filtering"
    );
}

#[test]
fn category_filtering_with_multiple_language_lessons() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Rust concurrency lesson",
        anchors: &[(AnchorKind::Symbol, "spawn")],
        categories: &["rust"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();
    db.store(&StoreLessonParams {
        text: "Dart async lesson",
        anchors: &[(AnchorKind::Symbol, "spawn")],
        categories: &["dart"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();
    db.store(&StoreLessonParams {
        text: "General concurrency lesson",
        anchors: &[(AnchorKind::Symbol, "spawn")],
        categories: &["concurrency"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let rust_ws = vec!["rust".to_string()];
    let results = db
        .query_for_context(&lang_ctx("spawn", &rust_ws))
        .unwrap()
        .lessons;
    assert_eq!(results.len(), 2);
    assert!(results.iter().any(|l| l.text.contains("Rust concurrency")));
    assert!(
        results
            .iter()
            .any(|l| l.text.contains("General concurrency"))
    );
    assert!(!results.iter().any(|l| l.text.contains("Dart async")));

    let dart_ws = vec!["dart".to_string()];
    let results = db
        .query_for_context(&lang_ctx("spawn", &dart_ws))
        .unwrap()
        .lessons;
    assert_eq!(results.len(), 2);
    assert!(results.iter().any(|l| l.text.contains("Dart async")));
    assert!(
        results
            .iter()
            .any(|l| l.text.contains("General concurrency"))
    );
    assert!(!results.iter().any(|l| l.text.contains("Rust concurrency")));
}

/// A shorthand for a language sutra *does* have an adapter for is folded onto
/// the canonical name at write time, so it filters exactly like the full name.
/// Before the `lang:` namespace these tags were unrecognised, which made the
/// lesson read as language-neutral and leak into every workspace.
#[test]
fn alias_language_tags_filter_like_their_canonical_name() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Python mutable default argument trap",
        anchors: &[(AnchorKind::Symbol, "handler")],
        categories: &["py"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let rust_ws = vec!["rust".to_string()];
    assert!(
        db.query_for_context(&lang_ctx("handler", &rust_ws))
            .unwrap()
            .lessons
            .is_empty(),
        "`py` lesson must not leak into a rust workspace"
    );

    let py_ws = vec!["python".to_string()];
    assert_eq!(
        db.query_for_context(&lang_ctx("handler", &py_ws))
            .unwrap()
            .lessons
            .len(),
        1,
        "`py` lesson should surface in a python workspace"
    );
}

/// A language sutra has no adapter for is still a language claim: it belongs in
/// no indexed workspace, and specifically not in all of them.
#[test]
fn unsupported_language_tags_do_not_leak() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Go slice aliasing gotcha",
        anchors: &[(AnchorKind::Symbol, "append_all")],
        categories: &["golang"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();
    // Not in any dictionary — the explicit prefix carries the claim.
    db.store(&StoreLessonParams {
        text: "Nim destructor ordering",
        anchors: &[(AnchorKind::Symbol, "append_all")],
        categories: &["lang:nim"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    for ws in [vec!["rust".to_string()], vec!["dart".to_string()]] {
        assert!(
            db.query_for_context(&lang_ctx("append_all", &ws))
                .unwrap()
                .lessons
                .is_empty(),
            "unsupported-language lesson must not surface in {ws:?}"
        );
    }
}

/// The `lang:` prefix is storage syntax, not part of the tag's name: the
/// explicit `category=` filter must see through it, including aliases. The
/// free-text search *tier*, by contrast, deliberately does not match language
/// tags — language is a scope, not an intent, and matching a query token like
/// "rust" against `lang:rust` is equivalent to "return every rust lesson"
/// (sutra/331). Reach language via `category=`, not the query tier.
#[test]
fn language_tags_reachable_by_category_filter_not_the_query_tier() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Ownership rules for temporaries",
        anchors: &[(AnchorKind::Symbol, "borrow")],
        categories: &["rust"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let by_name = LessonsSearchParams {
        category: Some("rust"),
        ..search_params()
    };
    assert_eq!(db.search(&by_name).unwrap().len(), 1, "category=rust");

    let by_alias = LessonsSearchParams {
        category: Some("rs"),
        ..search_params()
    };
    assert_eq!(db.search(&by_alias).unwrap().len(), 1, "category=rs");

    // Query tier: the token names the language tag but no word of the prose,
    // and language tags are excluded from the tier — so there is no hit.
    let by_query = LessonsSearchParams {
        query: Some("rust"),
        ..search_params()
    };
    assert_eq!(db.search(&by_query).unwrap().len(), 0, "query=rust");
}

/// Rows written before a language entered the dictionary are rewritten on open.
///
/// Migration 0007's rewrite list is frozen and cannot be amended once applied,
/// so a bare tag it never knew about would otherwise stay unprefixed forever —
/// wrong in both directions at once: invisible to the language filter (leaks
/// everywhere) and unreachable through `category=`, which normalises its
/// argument.
#[test]
fn stored_tags_predating_the_dictionary_are_normalized_on_open() {
    let dir = tempdir().unwrap();
    let id = {
        let db = LessonsDb::open(dir.path()).unwrap();
        let id = db
            .store(&StoreLessonParams {
                text: "Java equals/hashCode contract",
                anchors: &[(AnchorKind::Symbol, "equals")],
                categories: &[],
                source_task_ids: &[],
                project_origin: None,
            })
            .unwrap();
        // Bypass the writer to simulate a row from before `java` was known.
        db.conn_for_test()
            .execute(
                "INSERT INTO categories (lesson_id, tag) VALUES (?1, 'java')",
                [&id],
            )
            .unwrap();
        id
    };

    let db = LessonsDb::open(dir.path()).unwrap();
    let tags: Vec<String> = db
        .conn_for_test()
        .prepare("SELECT tag FROM categories WHERE lesson_id = ?1")
        .unwrap()
        .query_map([&id], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(tags, vec!["lang:java".to_string()], "rewritten on open");

    let rust_ws = vec!["rust".to_string()];
    assert!(
        db.query_for_context(&lang_ctx("equals", &rust_ws))
            .unwrap()
            .lessons
            .is_empty(),
        "migrated java lesson must not leak into a rust workspace"
    );

    let by_name = LessonsSearchParams {
        category: Some("java"),
        ..search_params()
    };
    assert_eq!(
        db.search(&by_name).unwrap().len(),
        1,
        "still reachable by the name it was written with"
    );
}

/// Technology tags that happen to name a data language stay topic tags.
///
/// `remember::enrich` emits `sql` automatically from the `sqlx` import, so
/// auto-claiming it as a language would bury every lesson anchored to
/// sqlx-importing code in no workspace at all.
#[test]
fn ambiguous_tech_names_are_not_language_claims() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Index the join column before it is filtered on",
        anchors: &[(AnchorKind::Symbol, "run_query")],
        categories: &["sql"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();
    db.store(&StoreLessonParams {
        text: "Window function frame defaults differ across engines",
        anchors: &[(AnchorKind::Symbol, "run_query")],
        categories: &["lang:sql"],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let rust_ws = vec!["rust".to_string()];
    let results = db
        .query_for_context(&lang_ctx("run_query", &rust_ws))
        .unwrap()
        .lessons;
    assert_eq!(
        results.len(),
        1,
        "bare `sql` stays a topic tag: {results:?}"
    );
    assert!(
        results[0].text.contains("Index the join"),
        "surviving lesson: {:?}",
        results[0].text
    );
}

// ---------------------------------------------------------------------------
// Citation lifecycle
// ---------------------------------------------------------------------------

#[test]
fn cite_increases_confidence() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Always use transactions",
            anchors: &[(AnchorKind::Symbol, "run_migrations")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let result = db.cite(&id, Some("sutra/158"), None).unwrap();
    assert_eq!(result.new_confidence, 1);
    assert!(!result.verified);
    assert!(!result.crossed_threshold);

    // Citation row recorded
    let conn = db.conn_for_test();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM citations WHERE lesson_id = ?1 AND field = 'cite'",
            rusqlite::params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
}

#[test]
fn cite_crosses_verification_threshold() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Always use transactions",
            anchors: &[],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let r1 = db.cite(&id, Some("task/1"), None).unwrap();
    assert_eq!(r1.new_confidence, 1);
    assert!(!r1.verified);
    assert!(!r1.crossed_threshold);

    let r2 = db.cite(&id, Some("task/2"), None).unwrap();
    assert_eq!(r2.new_confidence, 2);
    assert!(r2.verified);
    assert!(r2.crossed_threshold);

    // Third cite: still verified, but didn't *cross* this time
    let r3 = db.cite(&id, Some("task/3"), None).unwrap();
    assert_eq!(r3.new_confidence, 3);
    assert!(r3.verified);
    assert!(!r3.crossed_threshold);
}

#[test]
fn anti_verify_drops_confidence() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "lesson",
            anchors: &[],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    db.cite(&id, Some("task/1"), None).unwrap();
    db.cite(&id, Some("task/2"), None).unwrap();
    // Now verified with confidence 2

    let r = db.anti_verify(&id).unwrap();
    assert_eq!(r.new_confidence, 1);
    assert!(!r.verified);
}

#[test]
fn anti_verify_floors_at_zero() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "lesson",
            anchors: &[],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let r = db.anti_verify(&id).unwrap();
    assert_eq!(r.new_confidence, 0);
    assert!(!r.verified);
}

// ---------------------------------------------------------------------------
// Surfacing priority
// ---------------------------------------------------------------------------

#[test]
fn verified_suppresses_unverified_on_same_anchor() {
    let (_dir, db) = setup_lessons_db();
    let v_id = db
        .store(&StoreLessonParams {
            text: "verified lesson",
            anchors: &[(AnchorKind::Symbol, "target_fn")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    db.store(&StoreLessonParams {
        text: "unverified lesson",
        anchors: &[(AnchorKind::Symbol, "target_fn")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    // Verify the first lesson
    db.cite(&v_id, Some("t/1"), None).unwrap();
    db.cite(&v_id, Some("t/2"), None).unwrap();

    let ctx = symbol_ctx("target_fn", None);
    let cl = db.query_for_context(&ctx).unwrap();
    assert_eq!(cl.lessons.len(), 1);
    assert!(cl.lessons[0].text.contains("verified lesson"));
    assert!(!cl.lessons[0].text.contains("[unverified]"));
}

#[test]
fn unverified_surfaces_when_no_verified_on_same_anchor() {
    let (_dir, db) = setup_lessons_db();

    // Verified lesson on anchor "other_fn"
    let v_id = db
        .store(&StoreLessonParams {
            text: "verified on other",
            anchors: &[(AnchorKind::Symbol, "other_fn")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    db.cite(&v_id, Some("t/1"), None).unwrap();
    db.cite(&v_id, Some("t/2"), None).unwrap();

    // Unverified lesson on anchor "target_fn"
    db.store(&StoreLessonParams {
        text: "unverified on target",
        anchors: &[(AnchorKind::Symbol, "target_fn")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let ctx = symbol_ctx("target_fn", None);
    let cl = db.query_for_context(&ctx).unwrap();
    assert_eq!(cl.lessons.len(), 1);
    assert!(
        cl.lessons[0]
            .text
            .contains("[unverified] unverified on target")
    );
}

#[test]
fn unverified_tagged_when_no_verified_exist() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "some lesson",
        anchors: &[(AnchorKind::Symbol, "my_fn")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let ctx = symbol_ctx("my_fn", None);
    let cl = db.query_for_context(&ctx).unwrap();
    assert_eq!(cl.lessons.len(), 1);
    assert!(cl.lessons[0].text.starts_with("[unverified] "));
}

#[test]
fn duplicate_cite_is_idempotent() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "lesson",
            anchors: &[],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let r1 = db.cite(&id, Some("task/1"), None).unwrap();
    assert_eq!(r1.new_confidence, 1);

    // Same task cites again — should be no-op
    let r2 = db.cite(&id, Some("task/1"), None).unwrap();
    assert_eq!(r2.new_confidence, 1);
    assert!(!r2.verified);

    // Different task still works
    let r3 = db.cite(&id, Some("task/2"), None).unwrap();
    assert_eq!(r3.new_confidence, 2);
    assert!(r3.verified);
}

#[test]
fn multi_anchor_no_false_suppression() {
    let (_dir, db) = setup_lessons_db();

    // Verified lesson anchored to symbol "shared_fn" AND file "src/alpha.rs"
    let v_id = db
        .store(&StoreLessonParams {
            text: "verified multi-anchor",
            anchors: &[
                (AnchorKind::Symbol, "shared_fn"),
                (AnchorKind::File, "src/alpha.rs"),
            ],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    db.cite(&v_id, Some("t/1"), None).unwrap();
    db.cite(&v_id, Some("t/2"), None).unwrap();

    // Unverified lesson anchored ONLY to file "src/alpha.rs" (non-matching
    // in this context since we query by symbol "other_fn", file "src/beta.rs")
    // but ALSO anchored to symbol "other_fn" which IS the query symbol.
    // It shares file anchor "src/alpha.rs" with the verified lesson, but that
    // anchor didn't match this context — only "symbol:other_fn" matched.
    db.store(&StoreLessonParams {
        text: "unverified different context",
        anchors: &[
            (AnchorKind::Symbol, "other_fn"),
            (AnchorKind::File, "src/alpha.rs"),
        ],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    // Query for "other_fn" in file "src/beta.rs" — the file anchor
    // "src/alpha.rs" does NOT match this context.
    let ctx = MatchContext {
        symbol_name: "other_fn",
        file_path: Some("src/beta.rs"),
        imports: &[],
        project: None,
        workspace_languages: &[],
    };
    let cl = db.query_for_context(&ctx).unwrap();

    // The unverified lesson should surface because its matched anchor
    // (symbol:other_fn) doesn't overlap with the verified lesson's
    // matched anchor (symbol:shared_fn). The shared file anchor
    // "src/alpha.rs" didn't match this context so shouldn't cause
    // suppression.
    let has_unverified = cl
        .lessons
        .iter()
        .any(|l| l.text.contains("[unverified] unverified different context"));
    assert!(
        has_unverified,
        "unverified lesson should not be suppressed when the shared anchor didn't match this context"
    );
}

#[test]
fn cap_prioritizes_verified_over_unverified() {
    let (_dir, db) = setup_lessons_db();

    // Store 12 lessons: 2 verified on different symbols, 10 unverified on
    // different symbols. Query via a file anchor that matches all of them.
    let mut verified_ids = Vec::new();
    for i in 0..2 {
        let id = db
            .store(&StoreLessonParams {
                text: &format!("verified-{i}"),
                anchors: &[(AnchorKind::File, "src/big.rs")],
                categories: &[],
                source_task_ids: &[],
                project_origin: None,
            })
            .unwrap();
        db.cite(&id, Some(&format!("t/{i}a")), None).unwrap();
        db.cite(&id, Some(&format!("t/{i}b")), None).unwrap();
        verified_ids.push(id);
    }
    for i in 0..10 {
        db.store(&StoreLessonParams {
            text: &format!("unverified-{i}"),
            anchors: &[(AnchorKind::File, "src/big.rs")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    }

    let ctx = MatchContext {
        symbol_name: "",
        file_path: Some("src/big.rs"),
        imports: &[],
        project: None,
        workspace_languages: &[],
    };
    let cl = db.query_for_context(&ctx).unwrap();

    // Both verified lessons must be in the result (cap is 10)
    let verified_count = cl.lessons.iter().filter(|l| l.verified).count();
    assert_eq!(verified_count, 2, "all verified lessons should survive cap");
    // Verified should come first
    assert!(cl.lessons[0].verified);
    assert!(cl.lessons[1].verified);
}

// ---------------------------------------------------------------------------
// Staleness detection
// ---------------------------------------------------------------------------

#[test]
fn verification_snapshots_content_hash() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Always lock before write",
            anchors: &[(AnchorKind::Symbol, "write_data")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let resolver = |kind: &str, value: &str| -> Option<String> {
        if kind == "symbol" && value == "write_data" {
            Some("hash_abc123".to_string())
        } else {
            None
        }
    };

    // First cite — no threshold crossing yet
    db.cite(&id, Some("task/1"), Some(&resolver)).unwrap();

    let conn = db.conn_for_test();
    let av_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM anchor_verification WHERE lesson_id = ?1",
            rusqlite::params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(av_count, 0, "no snapshot before verification threshold");

    drop(conn);

    // Second cite — crosses threshold
    let r2 = db.cite(&id, Some("task/2"), Some(&resolver)).unwrap();
    assert!(r2.crossed_threshold);

    let conn = db.conn_for_test();
    let av_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM anchor_verification WHERE lesson_id = ?1",
            rusqlite::params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(av_count, 1, "snapshot created on verification");

    let stored_hash: String = conn
        .query_row(
            "SELECT content_hash FROM anchor_verification WHERE lesson_id = ?1",
            rusqlite::params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stored_hash, "hash_abc123");

    // verified_at set on lesson
    let verified_at: Option<String> = conn
        .query_row(
            "SELECT verified_at FROM lessons WHERE id = ?1",
            rusqlite::params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(verified_at.is_some(), "verified_at should be set");
}

#[test]
fn stale_when_content_changed() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Stale test lesson",
            anchors: &[(AnchorKind::Symbol, "my_fn")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let original_resolver = |kind: &str, value: &str| -> Option<String> {
        if kind == "symbol" && value == "my_fn" {
            Some("original_hash".to_string())
        } else {
            None
        }
    };

    db.cite(&id, Some("task/1"), Some(&original_resolver))
        .unwrap();
    db.cite(&id, Some("task/2"), Some(&original_resolver))
        .unwrap();

    // Content has changed
    let changed_resolver = |kind: &str, value: &str| -> Option<String> {
        if kind == "symbol" && value == "my_fn" {
            Some("changed_hash".to_string())
        } else {
            None
        }
    };

    let mut lessons = db
        .query_for_context(&symbol_ctx("my_fn", None))
        .unwrap()
        .lessons;
    assert_eq!(lessons.len(), 1);
    assert!(lessons[0].verified);
    assert_eq!(lessons[0].stale, None, "stale not yet applied");

    db.apply_staleness(&mut lessons, &changed_resolver).unwrap();
    assert_eq!(lessons[0].stale, Some(true));
}

#[test]
fn not_stale_when_content_unchanged() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Not stale lesson",
            anchors: &[(AnchorKind::Symbol, "stable_fn")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let resolver = |kind: &str, value: &str| -> Option<String> {
        if kind == "symbol" && value == "stable_fn" {
            Some("same_hash".to_string())
        } else {
            None
        }
    };

    db.cite(&id, Some("task/1"), Some(&resolver)).unwrap();
    db.cite(&id, Some("task/2"), Some(&resolver)).unwrap();

    let mut lessons = db
        .query_for_context(&symbol_ctx("stable_fn", None))
        .unwrap()
        .lessons;
    db.apply_staleness(&mut lessons, &resolver).unwrap();
    assert_eq!(lessons[0].stale, Some(false));
}

#[test]
fn unverified_has_no_stale_flag() {
    let (_dir, db) = setup_lessons_db();
    db.store(&StoreLessonParams {
        text: "Unverified lesson",
        anchors: &[(AnchorKind::Symbol, "some_fn")],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();

    let resolver = |_kind: &str, _value: &str| -> Option<String> { Some("any".to_string()) };

    let mut lessons = db
        .query_for_context(&symbol_ctx("some_fn", None))
        .unwrap()
        .lessons;
    assert!(!lessons[0].verified);
    db.apply_staleness(&mut lessons, &resolver).unwrap();
    assert_eq!(lessons[0].stale, None, "unverified lessons keep stale=None");
}

#[test]
fn multi_anchor_one_changed_is_stale() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Multi-anchor staleness",
            anchors: &[
                (AnchorKind::Symbol, "fn_a"),
                (AnchorKind::File, "src/lib.rs"),
            ],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let original_resolver = |kind: &str, value: &str| -> Option<String> {
        match (kind, value) {
            ("symbol", "fn_a") => Some("hash_a".to_string()),
            ("file", "src/lib.rs") => Some("hash_b".to_string()),
            _ => None,
        }
    };

    db.cite(&id, Some("task/1"), Some(&original_resolver))
        .unwrap();
    db.cite(&id, Some("task/2"), Some(&original_resolver))
        .unwrap();

    // Only the file anchor changed
    let partial_change_resolver = |kind: &str, value: &str| -> Option<String> {
        match (kind, value) {
            ("symbol", "fn_a") => Some("hash_a".to_string()),
            ("file", "src/lib.rs") => Some("hash_b_changed".to_string()),
            _ => None,
        }
    };

    let mut lessons = db
        .query_for_context(&symbol_ctx("fn_a", None))
        .unwrap()
        .lessons;
    db.apply_staleness(&mut lessons, &partial_change_resolver)
        .unwrap();
    assert_eq!(lessons[0].stale, Some(true), "any anchor change → stale");
}

#[test]
fn cite_without_resolver_still_works() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "No resolver lesson",
            anchors: &[(AnchorKind::Symbol, "no_ws_fn")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    // Cite with None resolver — should still cross threshold, just no snapshots
    let r1 = db.cite(&id, Some("task/1"), None).unwrap();
    assert!(!r1.crossed_threshold);
    let r2 = db.cite(&id, Some("task/2"), None).unwrap();
    assert!(r2.crossed_threshold);

    let conn = db.conn_for_test();
    let av_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM anchor_verification WHERE lesson_id = ?1",
            rusqlite::params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(av_count, 0, "no snapshots without resolver");
}

// ---------------------------------------------------------------------------
// Decay / archive
// ---------------------------------------------------------------------------

fn store_old_lesson(db: &LessonsDb, text: &str, symbol: &str, age_days: i64) -> String {
    let id = db
        .store(&StoreLessonParams {
            text,
            anchors: &[(AnchorKind::Symbol, symbol)],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    let conn = db.conn_for_test();
    conn.execute(
        &format!(
            "UPDATE lessons SET created_at = datetime('now', '-{age_days} days') WHERE id = ?1"
        ),
        rusqlite::params![id],
    )
    .unwrap();
    id
}

#[test]
fn archive_decayed_archives_old_unverified() {
    let (_dir, db) = setup_lessons_db();
    let old_id = store_old_lesson(&db, "Old lesson", "old_fn", 100);
    let _fresh_id = store_old_lesson(&db, "Fresh lesson", "fresh_fn", 1);

    let window = 30 * 86400; // 30 days
    let archived = db.archive_decayed(window).unwrap();
    assert_eq!(archived, 1);

    // Old lesson is archived
    let conn = db.conn_for_test();
    let is_archived: bool = conn
        .query_row(
            "SELECT archived FROM lessons WHERE id = ?1",
            rusqlite::params![old_id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(is_archived);
}

#[test]
fn archive_decayed_spares_verified() {
    let (_dir, db) = setup_lessons_db();
    let id = store_old_lesson(&db, "Verified old lesson", "verified_fn", 100);

    // Verify it
    db.cite(&id, Some("task/1"), None).unwrap();
    db.cite(&id, Some("task/2"), None).unwrap();

    let window = 30 * 86400;
    let archived = db.archive_decayed(window).unwrap();
    assert_eq!(archived, 0, "verified lessons are immune to decay");
}

#[test]
fn archive_decayed_spares_recently_cited() {
    let (_dir, db) = setup_lessons_db();
    let id = store_old_lesson(&db, "Cited lesson", "cited_fn", 100);

    // Cite once — sets last_cited, keeps it alive despite old created_at
    db.cite(&id, Some("task/1"), None).unwrap();

    let window = 30 * 86400;
    let archived = db.archive_decayed(window).unwrap();
    assert_eq!(archived, 0, "cited lessons are immune to decay");
}

#[test]
fn archived_excluded_from_surfacing() {
    let (_dir, db) = setup_lessons_db();
    let id = store_old_lesson(&db, "Soon archived", "archived_fn", 100);

    // Confirm it surfaces before archiving
    let lessons = db
        .query_for_context(&symbol_ctx("archived_fn", None))
        .unwrap()
        .lessons;
    assert_eq!(lessons.len(), 1);

    // Backdate last_surfaced so it's outside the decay window
    {
        let conn = db.conn_for_test();
        conn.execute(
            "UPDATE lessons SET last_surfaced = datetime('now', '-100 days') WHERE id = ?1",
            rusqlite::params![id],
        )
        .unwrap();
    }

    db.archive_decayed(30 * 86400).unwrap();

    let lessons = db
        .query_for_context(&symbol_ctx("archived_fn", None))
        .unwrap()
        .lessons;
    assert_eq!(lessons.len(), 0, "archived lessons stop surfacing");

    // But still findable via search with include_archived
    let results = db
        .search(&LessonsSearchParams {
            include_archived: true,
            ..search_params()
        })
        .unwrap();
    assert!(
        results.iter().any(|l| l.id == id),
        "archived lessons visible with include_archived"
    );
}

#[test]
fn archive_decayed_spares_recently_surfaced() {
    let (_dir, db) = setup_lessons_db();
    let id = store_old_lesson(&db, "Surfaced lesson", "surfaced_fn", 100);

    // Surface it (query_for_context sets last_surfaced)
    let _ = db
        .query_for_context(&symbol_ctx("surfaced_fn", None))
        .unwrap();

    let window = 30 * 86400;
    let archived = db.archive_decayed(window).unwrap();
    assert_eq!(archived, 0, "recently surfaced lessons are immune");

    // Now backdate last_surfaced too
    let conn = db.conn_for_test();
    conn.execute(
        "UPDATE lessons SET last_surfaced = datetime('now', '-100 days') WHERE id = ?1",
        rusqlite::params![id],
    )
    .unwrap();
    drop(conn);

    let archived = db.archive_decayed(window).unwrap();
    assert_eq!(archived, 1, "old-surfaced lessons get archived");
}

#[test]
fn archive_decayed_archives_old_cited_unverified() {
    let (_dir, db) = setup_lessons_db();
    let id = store_old_lesson(&db, "Old cited lesson", "old_cited_fn", 100);

    // Cite once (doesn't reach verification threshold)
    db.cite(&id, Some("task/1"), None).unwrap();

    // Backdate last_cited to outside the window
    let conn = db.conn_for_test();
    conn.execute(
        "UPDATE lessons SET last_cited = datetime('now', '-100 days') WHERE id = ?1",
        rusqlite::params![id],
    )
    .unwrap();
    drop(conn);

    let window = 30 * 86400;
    let archived = db.archive_decayed(window).unwrap();
    assert_eq!(archived, 1, "old-cited unverified lessons should decay");
}

#[test]
fn verified_without_snapshot_has_no_stale_flag() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Pre-migration verified lesson",
            anchors: &[(AnchorKind::Symbol, "legacy_fn")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    // Verify without a resolver (simulates pre-migration or no workspace)
    db.cite(&id, Some("task/1"), None).unwrap();
    db.cite(&id, Some("task/2"), None).unwrap();

    let resolver = |_kind: &str, _value: &str| -> Option<String> { Some("any_hash".to_string()) };

    let mut lessons = db
        .query_for_context(&symbol_ctx("legacy_fn", None))
        .unwrap()
        .lessons;
    assert!(lessons[0].verified);

    db.apply_staleness(&mut lessons, &resolver).unwrap();
    assert_eq!(
        lessons[0].stale, None,
        "verified without snapshot should be None, not Some(false)"
    );
}

// ---------------------------------------------------------------------------
// Bug reproductions (sutra/162 review)
// ---------------------------------------------------------------------------

#[test]
fn anti_verify_twice_same_lesson() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "lesson",
            anchors: &[],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    db.cite(&id, Some("task/1"), None).unwrap();
    db.cite(&id, Some("task/2"), None).unwrap();
    db.cite(&id, Some("task/3"), None).unwrap();
    // confidence = 3, verified

    let r1 = db.anti_verify(&id).unwrap();
    assert_eq!(r1.new_confidence, 2);
    assert!(r1.verified); // still at threshold

    // Second anti-verify should also succeed — different negative signal
    let r2 = db.anti_verify(&id);
    assert!(
        r2.is_ok(),
        "second anti_verify should not fail: {:?}",
        r2.err()
    );
    assert_eq!(r2.unwrap().new_confidence, 1);
}

#[test]
fn stale_when_anchor_deleted() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Lesson about deleted fn",
            anchors: &[(AnchorKind::Symbol, "deleted_fn")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let resolver = |kind: &str, value: &str| -> Option<String> {
        if kind == "symbol" && value == "deleted_fn" {
            Some("original_hash".to_string())
        } else {
            None
        }
    };

    db.cite(&id, Some("task/1"), Some(&resolver)).unwrap();
    db.cite(&id, Some("task/2"), Some(&resolver)).unwrap();
    // Now verified with snapshot

    // Symbol deleted — resolver returns None
    let gone_resolver = |_kind: &str, _value: &str| -> Option<String> { None };

    let mut lessons = db
        .query_for_context(&symbol_ctx("deleted_fn", None))
        .unwrap()
        .lessons;
    assert_eq!(lessons.len(), 1);

    db.apply_staleness(&mut lessons, &gone_resolver).unwrap();
    assert_eq!(
        lessons[0].stale,
        Some(true),
        "deleted anchor should be marked stale, not treated as current"
    );
}

// ---------------------------------------------------------------------------
// Phase 3 language-category filtering beyond the formerly hardcoded rust/dart
// ---------------------------------------------------------------------------

fn store_tagged(db: &LessonsDb, symbol: &str, categories: &[&str]) {
    db.store(&StoreLessonParams {
        text: "tagged lesson",
        anchors: &[(AnchorKind::Symbol, symbol)],
        categories,
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();
}

#[test]
fn language_tag_outside_the_formerly_hardcoded_pair_is_filtered() {
    let (_dir, db) = setup_lessons_db();
    store_tagged(&db, "shared_name", &["python"]);

    let rust_ws = vec!["rust".to_string()];
    let results = db
        .query_for_context(&lang_ctx("shared_name", &rust_ws))
        .unwrap()
        .lessons;
    assert!(
        results.is_empty(),
        "a python-tagged lesson must not surface in a rust-only workspace; \
         while the language set was hardcoded to rust/dart it leaked through, \
         because `python` was not recognised as a language tag at all and so \
         the lesson was treated as language-neutral"
    );
}

#[test]
fn rust_tag_filtered_out_of_a_python_workspace() {
    let (_dir, db) = setup_lessons_db();
    store_tagged(&db, "shared_name", &["rust"]);

    let python_ws = vec!["python".to_string()];
    let results = db
        .query_for_context(&lang_ctx("shared_name", &python_ws))
        .unwrap()
        .lessons;
    assert!(results.is_empty());
}

#[test]
fn language_tag_matches_workspace_case_insensitively() {
    let (_dir, db) = setup_lessons_db();
    store_tagged(&db, "shared_name", &["Rust"]);

    let rust_ws = vec!["rust".to_string()];
    let results = db
        .query_for_context(&lang_ctx("shared_name", &rust_ws))
        .unwrap()
        .lessons;
    assert_eq!(
        results.len(),
        1,
        "`Rust` is recognised as a language tag case-insensitively, so the \
         workspace membership test must be case-insensitive too, or the lesson \
         is dropped from its own language's workspace"
    );
}

#[test]
fn lesson_surfaces_when_any_of_its_language_tags_matches() {
    let (_dir, db) = setup_lessons_db();
    store_tagged(&db, "shared_name", &["rust", "dart"]);

    let dart_ws = vec!["dart".to_string()];
    let results = db
        .query_for_context(&lang_ctx("shared_name", &dart_ws))
        .unwrap()
        .lessons;
    assert_eq!(results.len(), 1, "language tags are OR-ed, not AND-ed");
}

// ---------------------------------------------------------------------------
// Guard path: open_existing (sutra/282)
//
// These cover the guard's latency contract, not its output. The guard runs as
// a blocking PreToolUse hook on every Edit/Write, so "does no work" is the
// property under test — an advisory feature must never be able to stall or
// mutate anything on the edit path.
// ---------------------------------------------------------------------------

#[test]
fn open_existing_returns_none_and_creates_nothing_when_absent() {
    let dir = tempdir().unwrap();
    let nested = dir.path().join("does-not-exist-yet");

    let opened = LessonsDb::open_existing(
        &nested,
        sutra::lessons::GUARD_BUSY_TIMEOUT_MS,
        sutra::lessons::GUARD_CANDIDATE_SCAN_LIMIT,
    )
    .unwrap();

    assert!(opened.is_none(), "absent store must not open");
    // The zero-match write path hinges on this: no directory, no empty schema,
    // no side effect from merely editing a file in a project that has no
    // lessons yet.
    assert!(!nested.exists(), "guard must not create the lessons dir");
}

#[test]
fn open_existing_does_not_update_last_surfaced() {
    let dir = tempdir().unwrap();
    let id = {
        let db = LessonsDb::open(dir.path()).unwrap();
        db.store(&StoreLessonParams {
            text: "Guard-surfaced lesson",
            anchors: &[(AnchorKind::Symbol, "guard_target")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap()
    };

    let guard_db = LessonsDb::open_existing(
        dir.path(),
        sutra::lessons::GUARD_BUSY_TIMEOUT_MS,
        sutra::lessons::GUARD_CANDIDATE_SCAN_LIMIT,
    )
    .unwrap()
    .expect("store exists");

    let lessons = guard_db
        .query_for_context(&symbol_ctx("guard_target", None))
        .unwrap()
        .lessons;
    assert_eq!(lessons.len(), 1, "read-only handle still surfaces");
    assert_eq!(lessons[0].id, id);

    let conn = guard_db.conn_for_test();
    let after: Option<String> = conn
        .query_row(
            "SELECT last_surfaced FROM lessons WHERE id = ?1",
            rusqlite::params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        after.is_none(),
        "guard handle must not take the write lock to record surfacing"
    );
}

#[test]
fn open_existing_rejects_writes_at_the_sqlite_level() {
    let dir = tempdir().unwrap();
    {
        let db = LessonsDb::open(dir.path()).unwrap();
        db.store(&StoreLessonParams {
            text: "anything",
            anchors: &[(AnchorKind::Symbol, "x")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    }

    let guard_db = LessonsDb::open_existing(dir.path(), 250, 256)
        .unwrap()
        .unwrap();
    let conn = guard_db.conn_for_test();
    // query_only backstops the Rust-side read_only flag: a write added to a
    // shared query path later must fail here rather than silently succeed.
    let err = conn.execute("UPDATE lessons SET confidence = 9", []);
    assert!(err.is_err(), "query_only must reject writes");
}

#[test]
fn guard_candidate_scan_is_bounded() {
    let dir = tempdir().unwrap();
    {
        let db = LessonsDb::open(dir.path()).unwrap();
        // More directory-anchored lessons than the guard's scan cap, all of
        // which match the file being written.
        for i in 0..(sutra::lessons::GUARD_CANDIDATE_SCAN_LIMIT + 20) {
            db.store(&StoreLessonParams {
                text: &format!("bulk lesson {i}"),
                anchors: &[(AnchorKind::Directory, "src")],
                categories: &[],
                source_task_ids: &[],
                project_origin: None,
            })
            .unwrap();
        }
    }

    let guard_db = LessonsDb::open_existing(dir.path(), 250, 8)
        .unwrap()
        .unwrap();
    let ctx = MatchContext {
        symbol_name: "",
        file_path: Some("src/guard.rs"),
        imports: &[],
        project: None,
        workspace_languages: &[],
    };
    let found = guard_db.query_for_context(&ctx).unwrap();
    // Scan capped at 8 rows, so at most 8 lessons can be considered — far
    // below the ~276 that match. Without the LIMIT this loads every anchor.
    assert!(
        found.lessons.len() + found.omitted <= 8,
        "expected bounded scan, got {} surfaced + {} omitted",
        found.lessons.len(),
        found.omitted
    );
}

// ---------------------------------------------------------------------------
// Guard path: import_pattern anchors reach non-Rust/Dart greenfield files
// (sutra/283)
//
// This is the chain sutra/276 promised and a hardcoded rust/dart language map
// silently broke: proposed content -> parse_proposed -> imports ->
// import_pattern anchor match. Exercised for Python and TypeScript, which
// previously produced no imports at all and so could never match.
// ---------------------------------------------------------------------------

fn import_ctx<'a>(file_path: &'a str, imports: &'a [&'a str]) -> MatchContext<'a> {
    MatchContext {
        symbol_name: "",
        file_path: Some(file_path),
        imports,
        project: None,
        workspace_languages: &[],
    }
}

#[test]
fn import_pattern_surfaces_for_greenfield_python() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Django models need explicit db_table on shared schemas",
            anchors: &[(AnchorKind::ImportPattern, "django*")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let parsed = sutra::guard::parse_proposed(
        &sutra::parser::adapter::default_registry(),
        "app/models.py",
        "import os\nfrom django.db import models\n\nclass Thing(models.Model):\n    pass\n",
    )
    .expect("python parses");
    let imports: Vec<&str> = parsed.imports.iter().map(|i| i.raw_path.as_str()).collect();

    let lessons = db
        .query_for_context(&import_ctx("app/models.py", &imports))
        .unwrap()
        .lessons;
    assert_eq!(
        lessons.len(),
        1,
        "django import_pattern anchor should match, got imports {imports:?}"
    );
    assert_eq!(lessons[0].id, id);
}

#[test]
fn import_pattern_surfaces_for_greenfield_typescript() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "Parse zod schemas at the boundary, not per-call",
            anchors: &[(AnchorKind::ImportPattern, "zod*")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let parsed = sutra::guard::parse_proposed(
        &sutra::parser::adapter::default_registry(),
        "web/app.ts",
        "import { z } from 'zod';\nexport const S = z.object({});\n",
    )
    .expect("typescript parses");
    let imports: Vec<&str> = parsed.imports.iter().map(|i| i.raw_path.as_str()).collect();

    let lessons = db
        .query_for_context(&import_ctx("web/app.ts", &imports))
        .unwrap()
        .lessons;
    assert_eq!(
        lessons.len(),
        1,
        "zod import_pattern anchor should match, got imports {imports:?}"
    );
    assert_eq!(lessons[0].id, id);
}

#[test]
fn symbol_anchor_outranks_directory_anchor() {
    let (_dir, db) = setup_lessons_db();
    let broad = db
        .store(&StoreLessonParams {
            text: "Everything under src is a bit fiddly",
            anchors: &[(AnchorKind::Directory, "src")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    let narrow = db
        .store(&StoreLessonParams {
            text: "refresh_index must not swallow the error",
            anchors: &[(AnchorKind::Symbol, "refresh_index")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    // Confidence alone would put the directory lesson first — specificity is
    // what has to overrule it.
    db.cite(&broad, None, None).unwrap();

    let ctx = MatchContext {
        symbol_name: "refresh_index",
        file_path: Some("src/index.rs"),
        imports: &[],
        project: None,
        workspace_languages: &[],
    };

    let lessons = db.query_for_context(&ctx).unwrap().lessons;
    assert_eq!(lessons.len(), 2);
    assert_eq!(lessons[0].id, narrow);

    // And it survives a cap of one, which is the point of the ranking.
    let capped = db.query_for_context_capped(&ctx, &[], 1).unwrap();
    assert_eq!(capped.lessons[0].id, narrow);
    assert_eq!(capped.omitted, 1);
}

#[test]
fn specificity_counts_only_the_anchors_that_matched() {
    let (_dir, db) = setup_lessons_db();
    // Carries a symbol anchor, but that anchor does not match this context —
    // it surfaces on the directory anchor and must be ranked as such.
    db.store(&StoreLessonParams {
        text: "Broad lesson with an unrelated symbol anchor",
        anchors: &[
            (AnchorKind::Symbol, "some_other_fn"),
            (AnchorKind::Directory, "src"),
        ],
        categories: &[],
        source_task_ids: &[],
        project_origin: None,
    })
    .unwrap();
    let file_anchored = db
        .store(&StoreLessonParams {
            text: "src/index.rs re-exports are load-bearing",
            anchors: &[(AnchorKind::File, "src/index.rs")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    let lessons = db
        .query_for_context(&MatchContext {
            symbol_name: "unrelated",
            file_path: Some("src/index.rs"),
            imports: &[],
            project: None,
            workspace_languages: &[],
        })
        .unwrap()
        .lessons;
    assert_eq!(lessons.len(), 2);
    assert_eq!(lessons[0].id, file_anchored);
}

// ---------------------------------------------------------------------------
// Out-of-band symbol matching (sutra/351): the guard edit touches several
// symbols at once and supplies them via `query_for_context_with_symbols`
// rather than a single focal `symbol_name`.
// ---------------------------------------------------------------------------

fn empty_ctx<'a>() -> MatchContext<'a> {
    MatchContext {
        symbol_name: "",
        file_path: None,
        imports: &[],
        project: None,
        workspace_languages: &[],
    }
}

#[test]
fn extra_symbols_match_symbol_anchors() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "touch alpha",
            anchors: &[(AnchorKind::Symbol, "alpha")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    // Supplied out-of-band, alpha fires; an unrelated touched symbol does not.
    let hit = db
        .query_for_context_with_symbols(&empty_ctx(), &["alpha", "gamma"])
        .unwrap()
        .lessons;
    assert_eq!(hit.len(), 1);
    assert_eq!(hit[0].id, id);

    let miss = db
        .query_for_context_with_symbols(&empty_ctx(), &["beta"])
        .unwrap()
        .lessons;
    assert!(miss.is_empty());

    // An empty touched set skips the symbol phase, exactly as an empty
    // `symbol_name` did before this change.
    let none = db
        .query_for_context_with_symbols(&empty_ctx(), &[])
        .unwrap()
        .lessons;
    assert!(none.is_empty());
}

#[test]
fn extra_symbols_match_on_short_name() {
    let (_dir, db) = setup_lessons_db();
    let id = db
        .store(&StoreLessonParams {
            text: "short match",
            anchors: &[(AnchorKind::Symbol, "helper")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    // Anchor stored as the short name matches a fully-qualified touched symbol.
    let hit = db
        .query_for_context_with_symbols(&empty_ctx(), &["Mod::helper"])
        .unwrap()
        .lessons;
    assert_eq!(hit.len(), 1);
    assert_eq!(hit[0].id, id);
}

#[test]
fn extra_symbols_union_with_focal_symbol_name() {
    let (_dir, db) = setup_lessons_db();
    let focal = db
        .store(&StoreLessonParams {
            text: "focal",
            anchors: &[(AnchorKind::Symbol, "focal_fn")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();
    let extra = db
        .store(&StoreLessonParams {
            text: "extra",
            anchors: &[(AnchorKind::Symbol, "extra_fn")],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap();

    // Both the focal `symbol_name` and the out-of-band set are matched.
    let ctx = MatchContext {
        symbol_name: "focal_fn",
        file_path: None,
        imports: &[],
        project: None,
        workspace_languages: &[],
    };
    let ids: std::collections::HashSet<String> = db
        .query_for_context_with_symbols(&ctx, &["extra_fn"])
        .unwrap()
        .lessons
        .into_iter()
        .map(|l| l.id)
        .collect();
    assert!(ids.contains(&focal));
    assert!(ids.contains(&extra));
}
