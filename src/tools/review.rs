use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

use crate::components;
use crate::constraints::DdEngine;
use crate::constraints::check::{
    self, AddedLines, ContentSource, DiffHead, DiffImportEdges, EvalScope, FactsSource,
};
use crate::db::Db;
use crate::error::Result;
use crate::freshness::{self, FreshnessLevel};
use crate::git;
use crate::parser::adapter::LanguageRegistry;
use crate::rules;
use crate::tools::changed_symbols::ChangedSymbols;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReviewArgs {
    #[serde(default)]
    pub workspace: String,
    /// "branch" (default), "staged", "unstaged", or a commit spec (e.g. "HEAD~3..HEAD", "abc123")
    #[serde(default)]
    pub diff: Option<String>,
}

pub use crate::constraints::ConstraintFinding;
use crate::waivers::Waived;

#[derive(Default)]
pub struct ReviewFindings {
    pub constraint_violations: Vec<ConstraintFinding>,
    pub resolved_constraint_violations: Vec<ConstraintFinding>,
    pub waived_constraint_violations: Vec<Waived<ConstraintFinding>>,
    pub constraint_parse_errors: Vec<rules::ConstraintParseError>,
    pub constraint_violations_total: usize,
    /// Report-only instance acks (sutra/305) on changed files, as JSON. Surfaced
    /// so acknowledged clones dropped from `constraint_violations` stay visible on
    /// the review surface, not silent (sutra/306) — parity with waivers.
    pub acknowledged: Vec<serde_json::Value>,
    /// Operator-facing warnings from resolving `.sutra/accepted.toml` against the
    /// live rules (unknown/ambiguous constraint refs). Surfaced so a waiver
    /// pointing at a deleted constraint is visible, not silently inert
    /// (sutra/308 hazard 4).
    pub accepted_warnings: Vec<String>,
}

pub fn handle(
    db: &Db,
    workspace_root: &Path,
    diff_mode: Option<&str>,
    dd_engine: Option<&DdEngine>,
) -> Result<serde_json::Value> {
    let mode = diff_mode.unwrap_or("branch");

    let scope = worktree_overlay(workspace_root, resolve_diff_entries(workspace_root, mode)?)?;
    let changed_paths = scope.paths();
    let (base_revision, head_revision) = (&scope.base_revision, &scope.head_revision);
    let registry = LanguageRegistry::for_index(db)?;
    let changed_symbols = changed_symbols(db, workspace_root, &registry, &scope)?;

    // One snapshot for paths, hunks, content and the event patch (sutra/495).
    let content = scope.content();
    let (findings, findings_error) = match diff_added_lines(workspace_root, base_revision, content)
        .and_then(|added_lines| {
            build_findings(
                db,
                workspace_root,
                &changed_paths,
                base_revision,
                DiffHead {
                    content,
                    added_lines: &added_lines,
                },
                dd_engine,
                &registry,
            )
        }) {
        Ok(f) => (f, None),
        Err(e) => (ReviewFindings::default(), Some(e.to_string())),
    };

    let shape_config = crate::similarity::diff::ShapeChangeConfig::default();
    let shape_changes = crate::similarity::diff::detect_shape_changes(
        db,
        workspace_root,
        &changed_paths,
        base_revision,
        head_revision.as_deref(),
        &registry,
        &shape_config,
    );

    let sibling_patterns = crate::tools::sibling_pattern::run_advisory(
        db,
        workspace_root,
        &scope,
        &registry,
        "review",
        mode,
    );

    let orphans = crate::tools::orphans::run_advisory(
        db,
        workspace_root,
        &scope,
        &registry,
        ("review", mode),
        sibling_patterns.patch(),
    );

    let dup_exists = crate::tools::dup_exists::run_advisory(
        db,
        workspace_root,
        &scope,
        &registry,
        ("review", mode),
        sibling_patterns.patch(),
    );

    let firing_log_error = record_constraint_firings(
        db,
        workspace_root,
        &scope,
        FiringSurface {
            surface: "review",
            diff_spec: mode,
            content,
        },
        &sibling_patterns,
        &findings.constraint_violations,
        &registry,
    );

    let mut result = compute(
        db,
        workspace_root,
        &changed_paths,
        &changed_symbols,
        &findings,
    )?;
    if let Some(obj) = result.as_object_mut() {
        obj.insert("diff_mode".into(), json!(mode));
        if let Some(err) = findings_error {
            obj.insert("findings_degraded".into(), json!(true));
            obj.insert("findings_error".into(), json!(err));
        }

        let shape_out: Vec<_> = shape_changes
            .iter()
            .filter(|c| c.quadrant == crate::similarity::diff::DiffQuadrant::SubtleStructural)
            .map(|c| {
                json!({
                    "file": c.file_path,
                    "symbol": c.symbol_name,
                    "text_delta": round3(c.text_delta),
                    "hrr_delta": round3(c.hrr_delta),
                    "quadrant": c.quadrant.as_str(),
                    "detail": format!(
                        "{}: text changed {:.0}% but structural shape changed {:.0}%",
                        c.symbol_name, c.text_delta * 100.0, c.hrr_delta * 100.0,
                    ),
                })
            })
            .collect();
        if !shape_out.is_empty() {
            obj.insert("hrr_shape_changes".into(), json!(shape_out));
        }
        obj.insert("sibling_patterns".into(), sibling_patterns.to_json());
        obj.insert("orphans".into(), orphans.to_json());
        obj.insert("dup_exists".into(), dup_exists.to_json());
        if let Some(e) = firing_log_error {
            obj.insert("constraint_firing_log_error".into(), json!(e));
        }
    }
    Ok(result)
}

/// A resolved diff: the changed files (renames carry `old_path`) and the two
/// revisions they are compared between.
pub struct DiffScope {
    pub entries: Vec<git::DiffFileEntry>,
    /// `""` (the index) for unstaged, `HEAD` for staged, an explicit revision
    /// otherwise. Read with `git show {base}:{path}`, so `""` resolves to the index.
    pub base_revision: String,
    /// `Some("")` for staged (the index), `None` for unstaged (the worktree), an
    /// explicit revision otherwise.
    pub head_revision: Option<String>,
}

impl DiffScope {
    pub fn paths(&self) -> Vec<String> {
        self.entries.iter().map(|e| e.path.to_string()).collect()
    }

    /// Where the head side's file content is read: the worktree for `None`,
    /// the index for `Some("")`, a commit otherwise.
    pub fn content(&self) -> ContentSource<'_> {
        match self.head_revision.as_deref() {
            Some(rev) => ContentSource::Revision(rev),
            None => ContentSource::Worktree,
        }
    }
}

/// Diff the symbols of `scope`'s files, reading each side as the scope does.
pub fn changed_symbols(
    db: &Db,
    workspace_root: &Path,
    registry: &LanguageRegistry,
    scope: &DiffScope,
) -> Result<ChangedSymbols> {
    let diff = crate::tools::symbol_diff::diff_files(
        workspace_root,
        registry,
        &scope.entries,
        &scope.base_revision,
        scope.head_revision.as_deref(),
    );
    ChangedSymbols::from_diff(db, &scope.paths(), diff)
}

/// The review compositor assesses current state (sutra/385): when the
/// requested diff ends at HEAD, the worktree is that diff plus uncommitted
/// edits, so review `base` to the worktree instead. Every consumer (changed
/// paths, added-line hunks, pattern content, the sibling check and the event
/// patch it hashes) then reads one snapshot, and a dirty edit is neither
/// attributed to a diff that does not hold it nor missed (sutra/495). A diff
/// that ends elsewhere (the staged index, a historical commit) has no worktree
/// counterpart and is reviewed as requested, as `sutra check` gates it.
pub fn worktree_overlay(workspace_root: &Path, scope: DiffScope) -> Result<DiffScope> {
    let at_head = match scope.head_revision.as_deref() {
        None | Some("") => false,
        Some(rev) => git::head_commit_hash(workspace_root).as_deref() == Some(rev),
    };
    if !at_head {
        return Ok(scope);
    }
    Ok(DiffScope {
        entries: git::git_diff_entries_to_worktree(workspace_root, &scope.base_revision)?,
        base_revision: scope.base_revision,
        head_revision: None,
    })
}

/// Resolve a diff-mode string (`"staged"` / `"unstaged"` / `"branch"` / a
/// commit spec) to its per-file entries, so a rename's base side is read from
/// its old path. Every mode detects renames (`--name-status -M`).
/// `head_revision` is `Some("")` for staged (the index), `None` for unstaged
/// (the worktree), and an explicit revision otherwise; `base_revision` is `""`
/// (the index) for unstaged, so both sides match what `git diff` compared.
pub fn resolve_diff_entries(workspace_root: &Path, mode: &str) -> Result<DiffScope> {
    let (entries, base_revision, head_revision) = match mode {
        "staged" => (
            git::git_diff_staged_entries(workspace_root)?,
            "HEAD".to_string(),
            Some(String::new()),
        ),
        // `git diff` compares the index to the worktree, so the base side is
        // the index too: reading HEAD would leak staged changes into an
        // unstaged review (sutra/458).
        "unstaged" => (
            git::git_diff_unstaged_entries(workspace_root)?,
            String::new(),
            None,
        ),
        "branch" => {
            let default_branch = git::detect_default_branch(workspace_root)?;
            let base = git::git_merge_base(workspace_root, &default_branch)?;
            let head = git::resolve_commit(workspace_root, "HEAD")?;
            let entries = git::git_diff_files(workspace_root, &base, &head)?;
            (entries, base, Some(head))
        }
        // Both sides become verified OIDs before anything reaches git: a raw
        // side starting with `-` would be read as a git option (sutra/493). An
        // empty side means HEAD, as in `git diff a..`.
        spec => {
            fn or_head(s: &str) -> &str {
                if s.is_empty() { "HEAD" } else { s }
            }
            let (base, head) = match spec.split_once("..") {
                Some((a, b)) => (Some(a), b),
                None => (None, spec),
            };
            let head = git::resolve_commit(workspace_root, or_head(head))?;
            let base = match base {
                Some(a) => git::resolve_commit(workspace_root, or_head(a))?,
                None => git::resolve_commit(workspace_root, &format!("{head}~1"))?,
            };
            let entries = git::git_diff_files(workspace_root, &base, &head)?;
            (entries, base, Some(head))
        }
    };
    Ok(DiffScope {
        entries,
        base_revision,
        head_revision,
    })
}

fn extract_outgoing_edges(
    content: &str,
    rel_path: &str,
    file_id: i64,
    workspace_root: &Path,
    id_map: &HashMap<&str, i64>,
) -> Option<Vec<(i64, i64)>> {
    let language = if rel_path.ends_with(".rs") {
        "rust"
    } else if rel_path.ends_with(".dart") {
        "dart"
    } else {
        return None;
    };
    let result = match crate::parser::parse_file(content, language, rel_path) {
        Ok(r) if r.parsed_ok => r,
        _ => return None,
    };
    // Review keeps test imports: its base edges are diffed against the index's
    // full edge set (`import_edges`, test edges included), and per-constraint
    // `include_tests` is applied downstream. The guard drops them (sutra/290).
    crate::import_edges::content_import_edges(
        workspace_root,
        rel_path,
        file_id,
        language,
        &result,
        id_map,
        crate::import_edges::TestImports::Keep,
    )
}

/// The lines a diff added on the side `content` reads, from `base_revision`,
/// so a match's line number and the hunk it falls in come from one snapshot.
pub fn diff_added_lines(
    workspace_root: &Path,
    base_revision: &str,
    content: ContentSource,
) -> Result<AddedLines> {
    let head = match content {
        ContentSource::Revision(rev) => Some(rev),
        ContentSource::Worktree => None,
    };
    let hunks = git::git_diff_hunks(workspace_root, base_revision, head)?;
    Ok(hunks
        .into_iter()
        .filter_map(|fh| {
            let ranges = fh.hunks.iter().map(git::Hunk::added_lines).collect();
            Some((fh.new_path?, ranges))
        })
        .collect())
}

pub fn build_findings(
    db: &Db,
    workspace_root: &Path,
    changed_paths: &[String],
    base_revision: &str,
    // Where forbidden-pattern content is read for the scoped files, and which of
    // its lines the diff added ([`diff_added_lines`]), both from the scope's
    // [`DiffScope::content`]: `sutra check` gates the requested snapshot; the
    // review compositor first overlays the worktree ([`worktree_overlay`]).
    head: DiffHead,
    shared_dd: Option<&DdEngine>,
    registry: &LanguageRegistry,
) -> Result<ReviewFindings> {
    let content = head.content;
    let _rules = rules::load_rules(workspace_root)?;
    let all_files = db.all_files()?;
    let id_map: HashMap<&str, i64> = all_files.iter().map(|f| (&*f.path, f.id)).collect();

    // Constraint evaluation via unified check core
    let changed_ids: HashSet<i64> = changed_paths
        .iter()
        .filter_map(|p| id_map.get(p.as_str()).copied())
        .collect();

    let mut old_edges: HashSet<(i64, i64)> = HashSet::new();
    let mut import_delta = DiffImportEdges::default();
    for path in changed_paths {
        let file_id = match id_map.get(path.as_str()) {
            Some(&id) => id,
            None => continue,
        };
        let old_content = match git::git_file_content_at(workspace_root, base_revision, path) {
            Ok(Some(c)) => c,
            Ok(None) => {
                import_delta.added_ids.insert(file_id);
                continue;
            }
            Err(_) => continue,
        };
        let Some(base_edges) =
            extract_outgoing_edges(&old_content, path, file_id, workspace_root, &id_map)
        else {
            continue;
        };
        old_edges.extend(base_edges.iter().copied());
        // Fan-in attribution compares like with like: the same extractor over
        // the requested snapshot, and only when both sides extracted (sutra/440).
        if let Some(head_content) = check::read_scoped_content(workspace_root, content, path)
            && let Some(head_edges) =
                extract_outgoing_edges(&head_content, path, file_id, workspace_root, &id_map)
        {
            import_delta.base_edges.extend(base_edges);
            import_delta.head_edges.extend(head_edges);
        }
    }

    // Changed stubs have no file row, so they never make it into changed_ids.
    let changed_pattern_only_paths: Vec<String> = changed_paths
        .iter()
        .filter(|p| crate::constraints::patterns::is_pattern_only_path(p, registry))
        .cloned()
        .collect();

    let changed_set: HashSet<&str> = changed_paths.iter().map(|p| p.as_str()).collect();

    let check_outcome = check::evaluate(
        &FactsSource::DdBacked {
            db,
            dd_engine: shared_dd,
        },
        workspace_root,
        EvalScope::ChangedFiles {
            changed_ids: &changed_ids,
            old_edges: &old_edges,
            import_delta: &import_delta,
            changed_pattern_only_paths: &changed_pattern_only_paths,
            content,
            changed_paths: &changed_set,
            added_lines: head.added_lines,
        },
        registry,
    )?;

    let constraint_violations = check_outcome.active;
    let resolved_constraint_violations = check_outcome.resolved;
    let waived_constraint_violations = check_outcome.waived;
    let constraint_violations_total =
        constraint_violations.len() + waived_constraint_violations.len();
    let constraint_parse_errors = check_outcome.parse_errors;
    let accepted_warnings = check_outcome.accepted_warnings;

    // Report-only instance acks on the changed files, so acknowledged clones
    // dropped from constraint_violations stay visible here (sutra/306).
    let acknowledged = crate::tools::constraints::acked_instances_json(db, Some(&changed_set))?;

    Ok(ReviewFindings {
        constraint_violations,
        resolved_constraint_violations,
        waived_constraint_violations,
        constraint_parse_errors,
        constraint_violations_total,
        acknowledged,
        accepted_warnings,
    })
}

/// Which surface fired, on which diff spec, reading findings from where.
pub struct FiringSurface<'a> {
    /// `review` or `check`.
    pub surface: &'a str,
    pub diff_spec: &'a str,
    /// Where the findings' files were read, so a site's line text comes from
    /// the same snapshot.
    pub content: ContentSource<'a>,
}

/// Record the active forbidden-pattern findings of a review or check in the
/// firing log, under the review event the sibling check resolved for the same
/// diff. Returns the failure, if any, for the surface to report: a firing that
/// was not logged is said so, never silently dropped.
pub fn record_constraint_firings(
    db: &Db,
    workspace_root: &Path,
    scope: &DiffScope,
    at: FiringSurface<'_>,
    sibling: &crate::tools::sibling_pattern::Advisory,
    findings: &[ConstraintFinding],
    registry: &LanguageRegistry,
) -> Option<String> {
    let FiringSurface {
        surface,
        diff_spec,
        content,
    } = at;
    let patch = match sibling.patch() {
        Ok(patch) => patch,
        Err(e) => {
            return Some(format!(
                "no review event: the diff could not be hashed: {e}"
            ));
        }
    };
    let anchor = git::head_commit_hash(workspace_root);
    let ctx = crate::db::firings::FiringContext {
        surface,
        diff_spec,
        base_rev: Some(&scope.base_revision),
        head_rev: scope.head_revision.as_deref(),
        anchor_commit: anchor.as_deref(),
    };
    crate::tools::firings::record_pattern_firings(
        db,
        workspace_root,
        &ctx,
        patch,
        findings,
        registry,
        |path| check::read_scoped_content(workspace_root, content, path),
    )
    .err()
    .map(|e| e.to_string())
}

/// Matches the diff adds that a rule's `justify` comment waives, with their
/// reasons. Listed on their own so a ritual reason (`// swallow: fine`) reads
/// as the non-answer it is (sutra/486).
pub fn justified(
    waived: &[Waived<ConstraintFinding>],
) -> impl Iterator<Item = &Waived<ConstraintFinding>> {
    waived
        .iter()
        .filter(|w| w.waived_by == crate::waivers::JUSTIFIED_BY)
}

/// One justified match as JSON: where, what, and the stated reason.
pub fn justified_json(w: &Waived<ConstraintFinding>) -> serde_json::Value {
    let f = &w.finding;
    json!({
        "rule": f.constraint_name.as_deref().unwrap_or(&f.constraint_id),
        "file": f.from_path,
        "line": f.line,
        "snippet": f.snippet,
        "enclosing_symbol": f.enclosing_symbol,
        "reason": w.rationale,
    })
}

fn file_freshness(db: &Db, workspace_root: &Path, path: &str) -> FreshnessLevel {
    db.file_by_path(path)
        .ok()
        .flatten()
        .map(|f| freshness::check_file(workspace_root, path, &f.last_parsed).into())
        .unwrap_or(FreshnessLevel::StaleIndex)
}

/// A review partner must have co-changed in at least this many commits. One
/// shared commit at jaccard >= 0.5 means both files were barely touched: born in
/// the same commit, or swept by one small sync drop. Across four repos about 6
/// of 81 such pairs were worth a look (sutra/476). Entity co-change uses the
/// same floor.
const MIN_PARTNER_SHARED_COMMITS: i64 = 2;

/// A co-changing file pair with no static edge between the two files: history
/// couples them, the code does not say why. `a`/`b` are file ids.
pub struct UncoupledPair {
    pub a: i64,
    pub b: i64,
    pub a_path: Arc<str>,
    pub b_path: Arc<str>,
    pub jaccard: f64,
    pub shared_commits: i64,
}

/// The workspace's co-change jaccard threshold. A malformed `components.toml`
/// is an error, not the default (sutra/432).
pub fn cochange_threshold(workspace_root: &Path) -> Result<f64> {
    Ok(components::load_config(workspace_root)?
        .cochange_threshold
        .unwrap_or(components::DEFAULT_COCHANGE_THRESHOLD))
}

/// Every co-change pair at or above `threshold` that shares at least
/// [`MIN_PARTNER_SHARED_COMMITS`], has no static edge, and pairs test with test
/// or source with source. Jaccard descending; ties keep query order.
pub fn uncoupled_cochange_pairs(db: &Db, threshold: f64) -> Result<Vec<UncoupledPair>> {
    let cochange_pairs = db.cochange_pairs_above_threshold(threshold)?;

    let all_files: HashMap<i64, Arc<str>> = db
        .all_files()?
        .into_iter()
        .map(|f| (f.id, f.path))
        .collect();

    let static_edges: HashSet<(i64, i64)> = db.static_file_edges()?.into_iter().collect();

    let mut pairs: Vec<UncoupledPair> = cochange_pairs
        .into_iter()
        .filter_map(|(a, b, jaccard, shared_commits)| {
            if shared_commits < MIN_PARTNER_SHARED_COMMITS {
                return None;
            }
            if static_edges.contains(&(a.min(b), a.max(b))) {
                return None;
            }
            let a_path = all_files.get(&a)?;
            let b_path = all_files.get(&b)?;
            if components::is_test_file(a_path) != components::is_test_file(b_path) {
                return None;
            }
            Some(UncoupledPair {
                a,
                b,
                a_path: Arc::clone(a_path),
                b_path: Arc::clone(b_path),
                jaccard,
                shared_commits,
            })
        })
        .collect();

    pairs.sort_by(|x, y| {
        y.jaccard
            .partial_cmp(&x.jaccard)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(pairs)
}

/// Co-change partners of the changed files that share no static edge with them.
/// A failure is an `Err`, never an empty list: "no partners" must mean the
/// history was read and none qualified (sutra/476).
fn behavioral_coupling(
    db: &Db,
    workspace_root: &Path,
    changed_paths: &[String],
) -> Result<Vec<serde_json::Value>> {
    let threshold = cochange_threshold(workspace_root)?;

    let mut changed_ids: HashMap<i64, &str> = HashMap::new();
    for p in changed_paths {
        if let Some(f) = db.file_by_path(p)? {
            changed_ids.insert(f.id, p.as_str());
        }
    }
    if changed_ids.is_empty() {
        return Ok(Vec::new());
    }

    Ok(uncoupled_cochange_pairs(db, threshold)?
        .into_iter()
        .filter_map(|pair| {
            let (changed_id, partner_path) = match (
                changed_ids.contains_key(&pair.a),
                changed_ids.contains_key(&pair.b),
            ) {
                (true, false) => (pair.a, pair.b_path),
                (false, true) => (pair.b, pair.a_path),
                _ => return None,
            };
            let changed_path = changed_ids.get(&changed_id)?;
            Some(json!({
                "changed_file": changed_path,
                "partner": partner_path,
                "jaccard": pair.jaccard,
                "shared_commits": pair.shared_commits,
            }))
        })
        .collect())
}

/// The review's JSON: what changed, per file and per symbol, and the
/// constraint findings over it. No score: a number saturates under a flat
/// blast radius and gets quoted instead of the sites (sutra/517).
pub fn compute(
    db: &Db,
    workspace_root: &Path,
    changed_paths: &[String],
    changed: &ChangedSymbols,
    findings: &ReviewFindings,
) -> Result<serde_json::Value> {
    if changed_paths.is_empty() {
        return Ok(json!({
            "changed_files": [],
            "changed_symbols": [],
            "constraint_violations": [],
            "resolved_constraint_violations": [],
            "constraint_violations_total": 0,
            "waived_constraint_violations": [],
        }));
    }

    let changed_files_out: Vec<_> = changed
        .files
        .iter()
        .map(|f| {
            let fl = file_freshness(db, workspace_root, &f.path);
            let mut entry = json!({
                "path": f.path, "symbol_changes": f.changes, "_freshness": fl,
            });
            if let Some(err) = &f.error {
                entry["symbol_diff_error"] = json!(err);
            }
            entry
        })
        .collect();

    let constraint_violations_out: Vec<_> = findings
        .constraint_violations
        .iter()
        .map(|v| {
            let mut entry = json!({
                "constraint_id": v.constraint_id,
                "constraint_name": v.constraint_name,
                "kind": v.constraint_kind,
                "severity": v.severity.as_str(),
                "provenance": v.provenance,
                "from": v.from_path,
                "to": v.to_path,
                "component_context": v.component_context,
                "detail": v.detail,
            });
            if let Some(line) = v.line {
                entry["line"] = json!(line);
            }
            if let Some(snippet) = &v.snippet {
                entry["snippet"] = json!(snippet);
            }
            if let Some(sym) = &v.enclosing_symbol {
                entry["enclosing_symbol"] = json!(sym);
            }
            entry
        })
        .collect();
    let resolved_constraint_violations_out: Vec<_> = findings
        .resolved_constraint_violations
        .iter()
        .map(|v| {
            let mut entry = json!({
                "constraint_id": v.constraint_id,
                "constraint_name": v.constraint_name,
                "kind": v.constraint_kind,
                "severity": v.severity.as_str(),
                "provenance": v.provenance,
                "from": v.from_path,
                "to": v.to_path,
                "component_context": v.component_context,
                "detail": v.detail,
            });
            if let Some(line) = v.line {
                entry["line"] = json!(line);
            }
            if let Some(snippet) = &v.snippet {
                entry["snippet"] = json!(snippet);
            }
            if let Some(sym) = &v.enclosing_symbol {
                entry["enclosing_symbol"] = json!(sym);
            }
            entry
        })
        .collect();
    let waived_constraint_violations_out: Vec<_> = findings
        .waived_constraint_violations
        .iter()
        .map(|v| {
            let mut entry = json!({
                "constraint_id": v.finding.constraint_id,
                "constraint_name": v.finding.constraint_name,
                "kind": v.finding.constraint_kind,
                "severity": v.finding.severity.as_str(),
                "from": v.finding.from_path,
                "to": v.finding.to_path,
                "component_context": v.finding.component_context,
                "detail": v.finding.detail,
                "waived": true,
                "rationale": v.rationale,
                "waived_by": v.waived_by,
            });
            if let Some(line) = v.finding.line {
                entry["line"] = json!(line);
            }
            if let Some(snippet) = &v.finding.snippet {
                entry["snippet"] = json!(snippet);
            }
            if let Some(sym) = &v.finding.enclosing_symbol {
                entry["enclosing_symbol"] = json!(sym);
            }
            entry
        })
        .collect();
    let (behavioral, behavioral_error) =
        match behavioral_coupling(db, workspace_root, changed_paths) {
            Ok(entries) => (entries, None),
            Err(e) => (Vec::new(), Some(e.to_string())),
        };

    let mut result = json!({
        "changed_files": changed_files_out,
        "changed_symbols": changed.to_json(),
        "constraint_violations": constraint_violations_out,
        "resolved_constraint_violations": resolved_constraint_violations_out,
        "constraint_violations_total": findings.constraint_violations_total,
        "waived_constraint_violations": waived_constraint_violations_out,
    });
    if !behavioral.is_empty() {
        result["behavioral_coupling"] = json!(behavioral);
    }
    if let Some(err) = behavioral_error {
        result["behavioral_coupling_error"] = json!(err);
    }
    let justified_out: Vec<_> = justified(&findings.waived_constraint_violations)
        .map(justified_json)
        .collect();
    if !justified_out.is_empty() {
        result["justified"] = json!(justified_out);
    }
    if !findings.acknowledged.is_empty() {
        result["acknowledged"] = json!(findings.acknowledged);
    }
    if !findings.accepted_warnings.is_empty() {
        result["accepted_warnings"] = json!(findings.accepted_warnings);
    }
    if !findings.constraint_parse_errors.is_empty() {
        result["constraint_parse_errors"] = json!(
            findings
                .constraint_parse_errors
                .iter()
                .map(|e| json!({
                    "severity": "blocking",
                    "index": e.index,
                    "name": e.name,
                    "error": e.error,
                    "detail": format!(
                        "malformed [[constraint]] at index {}{}: {}",
                        e.index,
                        e.name.as_deref().map(|n| format!(" (name: {n})")).unwrap_or_default(),
                        e.error,
                    ),
                }))
                .collect::<Vec<_>>()
        );
    }
    Ok(result)
}

fn round3(v: f64) -> f64 {
    (v * 1000.0).round() / 1000.0
}
