use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, params};
use serde::Deserialize;

use crate::constraints::check::{self, CheckOutcome, DiffImportEdges, EvalScope, FactsSource};
use crate::parser::ParseResult;
use crate::parser::adapter::LanguageRegistry;
use crate::rules::{self, Severity};

mod session_dedup;

pub const DEFAULT_PAGERANK_MIN: f64 = 0.05;
pub const DEFAULT_BLAST_MIN: i64 = 10;
pub const DEFAULT_ACK_TTL_SECS: u64 = 600;

#[derive(Debug, Clone, Copy)]
pub struct GuardConfig {
    pub pagerank_min: f64,
    pub blast_min: i64,
    pub ack_ttl_secs: u64,
}

impl Default for GuardConfig {
    fn default() -> Self {
        Self {
            pagerank_min: DEFAULT_PAGERANK_MIN,
            blast_min: DEFAULT_BLAST_MIN,
            ack_ttl_secs: DEFAULT_ACK_TTL_SECS,
        }
    }
}

impl GuardConfig {
    pub fn from_env() -> Self {
        let mut cfg = Self::default();
        if let Ok(v) = std::env::var("SUTRA_GUARD_PAGERANK_MIN")
            && let Ok(parsed) = v.parse::<f64>()
            && parsed.is_finite()
            && parsed >= 0.0
        {
            cfg.pagerank_min = parsed;
        }
        if let Ok(v) = std::env::var("SUTRA_GUARD_BLAST_MIN")
            && let Ok(parsed) = v.parse::<i64>()
            && parsed >= 0
        {
            cfg.blast_min = parsed;
        }
        if let Ok(v) = std::env::var("SUTRA_GUARD_ACK_TTL_SECS")
            && let Ok(parsed) = v.parse::<u64>()
        {
            cfg.ack_ttl_secs = parsed;
        }
        cfg
    }

    pub fn is_disabled() -> bool {
        std::env::var("SUTRA_GUARD_DISABLE")
            .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
            .unwrap_or(false)
    }
}

#[derive(Debug, Deserialize)]
pub struct HookInput {
    pub tool_name: String,
    pub tool_input: ToolInput,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub hook_event_name: Option<String>,
    /// Claude Code passes this in the PreToolUse hook JSON; it scopes lesson
    /// dedup (sutra/350). `default` so a harness that omits it degrades to
    /// no dedup rather than failing to parse.
    #[serde(default)]
    pub session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ToolInput {
    pub file_path: Option<String>,
    pub old_string: Option<String>,
    pub new_string: Option<String>,
    pub content: Option<String>,
}

pub fn is_additive_edit(tool_input: &ToolInput) -> bool {
    match (&tool_input.old_string, &tool_input.new_string) {
        (Some(old), Some(new)) => {
            let old_lines: Vec<&str> = old.lines().collect();
            let new_lines: Vec<&str> = new.lines().collect();
            if old_lines.len() > new_lines.len() {
                return false;
            }
            let mut old_idx = 0;
            for new_line in &new_lines {
                if old_idx < old_lines.len() && *new_line == old_lines[old_idx] {
                    old_idx += 1;
                }
            }
            old_idx == old_lines.len()
        }
        _ => false,
    }
}

#[derive(Debug, Clone)]
pub enum GuardDecision {
    Allow,
    Deny { reason: String },
}

#[derive(Debug, Clone)]
pub struct FileFacts {
    pub rel_path: String,
    pub pagerank: f64,
    pub blast_radius: i64,
    pub hot_symbols: Vec<(String, f64)>,
}

pub fn evaluate(facts: &FileFacts, cfg: &GuardConfig, ack_fresh: bool) -> GuardDecision {
    let hot_pagerank = facts.pagerank >= cfg.pagerank_min;
    let hot_blast = facts.blast_radius >= cfg.blast_min;
    if !hot_pagerank && !hot_blast {
        return GuardDecision::Allow;
    }
    if ack_fresh {
        return GuardDecision::Allow;
    }
    GuardDecision::Deny {
        reason: format_deny_reason(facts, cfg, hot_pagerank, hot_blast),
    }
}

fn format_deny_reason(
    facts: &FileFacts,
    cfg: &GuardConfig,
    hot_pagerank: bool,
    hot_blast: bool,
) -> String {
    let mut triggers: Vec<String> = Vec::new();
    if hot_pagerank {
        triggers.push(format!(
            "PageRank {:.4} >= {:.4}",
            facts.pagerank, cfg.pagerank_min
        ));
    }
    if hot_blast {
        triggers.push(format!(
            "blast radius {} >= {}",
            facts.blast_radius, cfg.blast_min
        ));
    }

    let top_sym = facts
        .hot_symbols
        .first()
        .map(|(name, _)| name.as_str())
        .unwrap_or(&facts.rel_path);

    let mut reason = format!(
        "STOP: `{}` is load-bearing ({}). Call `sutra_impact` with \
         symbol=\"{}\" FIRST to review direct and transitive importers, \
         then retry the edit. Opt out: `SUTRA_GUARD_DISABLE=1`.",
        facts.rel_path,
        triggers.join(", "),
        top_sym,
    );
    if !facts.hot_symbols.is_empty() {
        let parts: Vec<String> = facts
            .hot_symbols
            .iter()
            .map(|(name, rank)| format!("{name} (pr={rank:.3})"))
            .collect();
        reason.push_str(" Hot symbols in this file: ");
        reason.push_str(&parts.join(", "));
        reason.push('.');
    }
    reason
}

pub fn render_stdout(decision: &GuardDecision, event_name: Option<&str>) -> Option<String> {
    match decision {
        GuardDecision::Allow => None,
        GuardDecision::Deny { reason } => {
            if event_name == Some("BeforeTool") {
                Some(serde_json::json!({ "decision": "deny", "reason": reason }).to_string())
            } else {
                Some(
                    serde_json::json!({
                        "hookSpecificOutput": {
                            "hookEventName": "PreToolUse",
                            "permissionDecision": "deny",
                            "permissionDecisionReason": reason,
                        }
                    })
                    .to_string(),
                )
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Lessons surfacing (advisory)
// ---------------------------------------------------------------------------

/// Max lessons surfaced on a single write. Deliberately tighter than
/// `lessons::CONTEXT_SURFACING_CAP` — the guard fires on every edit, so its
/// budget is a per-write nudge, not a report.
pub const GUARD_LESSON_CAP: usize = 2;

pub fn lessons_disabled() -> bool {
    std::env::var("SUTRA_GUARD_LESSONS_DISABLE")
        .map(|v| matches!(v.as_str(), "1" | "true" | "yes"))
        .unwrap_or(false)
}

/// Look up lessons anchored to the file being written.
///
/// This is the only surfacing path that reaches greenfield code: the other
/// two (`sutra_symbol`, `sutra_impact`) key off a symbol or an already-indexed
/// scope, neither of which exists yet when a new file is being written. Here
/// the proposed content supplies the imports, so `import_pattern` anchors match
/// before the code below them is written.
///
/// Returns a rendered advisory block, or `None` when nothing matches.
pub fn lessons_for_proposed(
    conn: &Connection,
    project_root: &Path,
    rel_path: &str,
    parsed: Option<&ParseResult>,
    touched_symbols: &[&str],
    session_id: Option<&str>,
) -> Option<String> {
    lessons_for_proposed_in(
        conn,
        &sutra_db_dir(),
        project_root,
        rel_path,
        parsed,
        touched_symbols,
        session_id,
    )
}

/// Body of [`lessons_for_proposed`] with the store directory injected, so tests
/// can point at a temp dir without mutating the process-global `SUTRA_DB_DIR`.
/// Both the lessons store and the session-dedup store live under `db_dir`.
fn lessons_for_proposed_in(
    conn: &Connection,
    db_dir: &Path,
    project_root: &Path,
    rel_path: &str,
    parsed: Option<&ParseResult>,
    touched_symbols: &[&str],
    session_id: Option<&str>,
) -> Option<String> {
    if lessons_disabled() {
        return None;
    }

    // `open_existing`, never `open`: this runs inside a blocking PreToolUse
    // hook on every write. It must not create the store, migrate it, archive
    // decayed rows, or wait 5s on a lock — see the doc comment there. A `None`
    // here (no store yet) costs one `exists()` and nothing else, which is what
    // keeps zero-match writes off the sqlite path entirely.
    let ldb = crate::lessons::LessonsDb::open_existing(
        db_dir,
        crate::lessons::GUARD_BUSY_TIMEOUT_MS,
        crate::lessons::GUARD_CANDIDATE_SCAN_LIMIT,
    )
    .ok()??;

    let imports: Vec<&str> = parsed
        .map(|p| p.imports.iter().map(|i| i.raw_path.as_str()).collect())
        .unwrap_or_default();

    let ws_langs = indexed_languages(conn);

    let ctx = crate::lessons::MatchContext {
        symbol_name: "",
        file_path: Some(rel_path),
        imports: &imports,
        project: project_root.file_name().and_then(|n| n.to_str()),
        workspace_languages: &ws_langs,
    };

    // Symbol-anchored lessons fire on the symbols this edit actually touches
    // (sutra/351). `symbol_name` stays empty — a proposed edit has no single
    // focal symbol — and the touched set widens the symbol-anchor phase.
    let mut found = ldb
        .query_for_context_with_symbols(&ctx, touched_symbols)
        .ok()?;
    if found.lessons.is_empty() {
        return None;
    }

    // Session-scoped dedup (sutra/350): surface a given lesson id at most once
    // per session. The guard is a fresh process per edit and Claude Code keeps
    // every prior turn's injected advisory in the conversation, so re-emitting
    // an identical block on the next edit is near-pure token waste. Fail-open
    // throughout: a store that won't open, read, or write leaves `found`
    // untouched, so the worst case is the old re-emit — never a blocked edit.
    // A missing `session_id` skips dedup entirely (old behaviour) — the store
    // is opened only when a session id is present, so a sessionless edit never
    // materialises it.
    let dedup =
        session_id.and_then(|sid| Some((session_dedup::SessionDedup::open(db_dir).ok()?, sid)));
    if let Some((store, sid)) = &dedup {
        // A read error yields an empty set → nothing filtered → fail-open.
        let seen = store.surfaced_in_session(sid).unwrap_or_default();
        found.lessons.retain(|l| !seen.contains(&l.id));
        if found.lessons.is_empty() {
            return None;
        }
    }

    let (note, shown) = format_lesson_advisory(&found, rel_path);

    // Record only what was actually shown — the suppressed/"more matched"
    // lessons are pointed at, not surfaced, so they stay eligible for a later
    // edit where they might be the one shown.
    if let Some((store, sid)) = &dedup {
        let _ = store.record(sid, &shown);
    }

    Some(note)
}

/// Select what the guard puts in front of the agent. Verified lessons fill the
/// cap first; a single unverified *hypothesis* takes a remaining slot, but never
/// crowds out a verified match (sutra/331). An unverified lesson is only ever
/// cited — and so promoted to verified — when it surfaces, so we keep exactly
/// one alive in this channel rather than starve that loop. Suppressed lessons
/// get a `file=` retrieval pointer, but it is an exact file-anchor lookup
/// (sutra/331 decision #3): lessons surfaced here via a directory, glob, or
/// import-pattern anchor are counted but won't come back through it, so the
/// pointer is worded to promise only the exact-path subset, not the whole count.
/// Returns the rendered advisory block and the ids of the lessons actually
/// shown in it (not the pointed-at "more" ones) — the caller records those for
/// session dedup (sutra/350). The ids borrow `found`, so the caller records
/// them before dropping it and no allocation is needed.
fn format_lesson_advisory<'a>(
    found: &'a crate::lessons::ContextLessons,
    rel_path: &str,
) -> (String, Vec<&'a str>) {
    let (verified, unverified): (Vec<_>, Vec<_>) = found.lessons.iter().partition(|l| l.verified);

    let mut shown: Vec<&crate::lessons::SurfacedLesson> =
        verified.iter().take(GUARD_LESSON_CAP).copied().collect();
    let mut shown_unverified = 0usize;
    if shown.len() < GUARD_LESSON_CAP && !unverified.is_empty() {
        shown.push(unverified[0]);
        shown_unverified = 1;
    }

    let mut out = String::from("sutra lessons anchored to this file (advisory, not blocking):\n");
    for l in &shown {
        out.push_str(&format!("- {} [{}]\n", l.text, l.id));
    }

    // Suppressed unverified lessons stay one query away rather than riding
    // every subsequent edit's context. The pointer recovers only the ones
    // anchored to this exact path (see the fn doc), so it is worded as such.
    let more_unverified = unverified.len() - shown_unverified;
    if more_unverified > 0 {
        out.push_str(&format!(
            "({more_unverified} more unverified — `sutra_lessons(file=\"{rel_path}\", verified=false)` for any anchored to this exact path)\n"
        ));
    }
    // `omitted` is what the store dropped at its own cap; add the verified
    // matches this tighter per-write cap left out.
    let more = verified.len().saturating_sub(GUARD_LESSON_CAP) + found.omitted;
    if more > 0 {
        out.push_str(&format!(
            "({more} more matched — `sutra_lessons(file=\"{rel_path}\")` for any anchored to this exact path)\n"
        ));
    }
    out.push_str("If one of these applies, cite it: `sutra_remember(cite=\"<id>\")`.");
    let shown_ids = shown.iter().map(|l| l.id.as_str()).collect();
    (out, shown_ids)
}

/// Render an advisory note for the model. Unlike `render_stdout` this never
/// denies — it rides the PreToolUse `additionalContext` channel so the agent
/// sees the lesson while the write still proceeds.
pub fn render_advisory_stdout(note: &str, event_name: Option<&str>) -> Option<String> {
    if event_name == Some("BeforeTool") {
        return None;
    }
    Some(
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PreToolUse",
                "additionalContext": note,
            }
        })
        .to_string(),
    )
}

pub fn workspace_id_from_path(root: &Path) -> String {
    root.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("workspace")
        .to_lowercase()
        .replace(' ', "-")
}

pub fn sutra_db_dir() -> PathBuf {
    std::env::var("SUTRA_DB_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
            PathBuf::from(home).join(".sutra")
        })
}

fn fnv1a_64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &byte in data {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub fn ack_path(project_root: &Path, rel_path: &str) -> PathBuf {
    let digest = format!("{:016x}", fnv1a_64(rel_path.as_bytes()));
    project_root.join(".sutra").join("acks").join(digest)
}

pub fn touch_ack(project_root: &Path, rel_path: &str) {
    let path = ack_path(project_root, rel_path);
    if let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let _ = std::fs::write(&path, ts.to_string());
}

pub fn ack_is_fresh(project_root: &Path, rel_path: &str, ttl_secs: u64) -> bool {
    let path = ack_path(project_root, rel_path);
    let Ok(meta) = std::fs::metadata(&path) else {
        return false;
    };
    let Ok(mtime) = meta.modified() else {
        return false;
    };
    let Ok(elapsed) = SystemTime::now().duration_since(mtime) else {
        return false;
    };
    elapsed < Duration::from_secs(ttl_secs)
}

pub fn find_project_root(start: &Path) -> Option<PathBuf> {
    let mut current = start.to_path_buf();
    for _ in 0..20 {
        if current.join(".git").exists() {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
    }
    None
}

pub fn relativize_file_path(project_root: &Path, file_path: &Path) -> Option<String> {
    let canonical_root = project_root.canonicalize().ok()?;
    let canonical_file = file_path
        .canonicalize()
        .ok()
        .unwrap_or_else(|| file_path.to_path_buf());
    canonical_file
        .strip_prefix(&canonical_root)
        .ok()
        .or_else(|| file_path.strip_prefix(project_root).ok())
        .map(|p| p.to_string_lossy().into_owned())
}

// ---------------------------------------------------------------------------
// Constraint checking (lightweight, per-edit)
// ---------------------------------------------------------------------------

pub use crate::constraints::ConstraintFinding;

pub fn build_proposed_content(
    tool_input: &ToolInput,
    project_root: &Path,
    rel_path: &str,
) -> Option<String> {
    match (&tool_input.old_string, &tool_input.new_string) {
        (Some(old), Some(new)) => {
            let abs_path = project_root.join(rel_path);
            let current = std::fs::read_to_string(&abs_path).ok()?;
            let proposed = current.replacen(old.as_str(), new.as_str(), 1);
            if proposed == current {
                None
            } else {
                Some(proposed)
            }
        }
        _ => tool_input.content.clone(),
    }
}

/// Qualified names of the symbols an edit actually modifies, for symbol-anchored
/// lesson matching (sutra/351).
///
/// `parsed` names *every* symbol in the whole proposed file, so feeding all of
/// them would fire a symbol anchor on any edit to a file that merely contains
/// the symbol — no more precise than a file anchor. So for a targeted
/// `old_string`→`new_string` edit we intersect the changed line span with the
/// proposed symbol spans and keep only the overlap. A full-content write (no
/// `old_string`, e.g. a new file) has no sub-file region, so every symbol is in
/// play and all are returned.
///
/// Fail-open toward a superset: anything that stops us locating the region (an
/// unreadable file, an `old_string` no longer present) returns all symbols. The
/// result only ever *widens* symbol matching, so a superset over-surfaces at
/// worst — it never blocks or drops an edit.
pub fn edit_touched_symbols<'a>(
    tool_input: &ToolInput,
    project_root: &Path,
    rel_path: &str,
    parsed: &'a ParseResult,
) -> Vec<&'a str> {
    let all = || {
        crate::parser::flatten_symbols(&parsed.symbols)
            .into_iter()
            .map(|s| s.qualified_name.as_str())
            .collect::<Vec<_>>()
    };

    let (Some(old), Some(new)) = (&tool_input.old_string, &tool_input.new_string) else {
        // Full-content write / create: the whole file is the edit.
        return all();
    };

    let Ok(current) = std::fs::read_to_string(project_root.join(rel_path)) else {
        return all();
    };
    // Mirror `build_proposed_content`: the first occurrence is what was
    // replaced. The prefix before `off` is byte-identical in the current and
    // proposed content, so the 1-based start line is shared; the replacement
    // then occupies `new`'s lines from there. Parser line numbers are 1-based
    // with inclusive `end_line`, so the overlap test matches that convention.
    let Some(off) = current.find(old.as_str()) else {
        return all();
    };
    let changed_start = current[..off].matches('\n').count() + 1;
    let changed_end = changed_start + new.matches('\n').count();

    crate::parser::flatten_symbols(&parsed.symbols)
        .into_iter()
        .filter(|s| s.start_line <= changed_end && s.end_line >= changed_start)
        .map(|s| s.qualified_name.as_str())
        .collect()
}

/// Languages the index holds — the guard's stand-in for the workspace's
/// declared languages, which it never loads. Covers proposed files that are not
/// indexed yet. Empty on a read failure, which routes as the default registry.
fn indexed_languages(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT DISTINCT language FROM files")
        .and_then(|mut stmt| stmt.query_map([], |row| row.get(0))?.collect())
        .unwrap_or_default()
}

/// The registry the guard routes paths with: shared extensions (`.h`) resolve
/// as they do for the workspace's own parse (sutra/532).
pub fn indexed_registry(conn: &Connection) -> LanguageRegistry {
    LanguageRegistry::for_languages(&indexed_languages(conn))
}

pub fn parse_proposed(
    registry: &LanguageRegistry,
    rel_path: &str,
    proposed_content: &str,
) -> Option<ParseResult> {
    let language = registry.language_for_path(rel_path)?;
    // swallow: mid-edit proposed content may not parse; the guard then falls
    // back to the indexed state, same as an unparseable tree below.
    let result = crate::parser::parse_file(proposed_content, language, rel_path).ok()?;
    if result.parsed_ok { Some(result) } else { None }
}

pub fn is_signature_preserving(conn: &Connection, file_id: i64, result: &ParseResult) -> bool {
    type Key = (String, String, Option<String>, Option<String>);

    let mut proposed_keys: Vec<Key> = crate::parser::flatten_symbols(&result.symbols)
        .into_iter()
        .map(|s| {
            (
                s.qualified_name.clone(),
                s.kind.as_str().to_string(),
                s.signature_hash.clone(),
                s.visibility.clone(),
            )
        })
        .collect();
    proposed_keys.sort();

    let mut stmt = match conn.prepare(
        "SELECT qualified_name, kind, signature_hash, visibility FROM symbols WHERE file_id = ?1",
    ) {
        Ok(s) => s,
        Err(_) => return false,
    };
    let mut indexed_keys: Vec<Key> = match stmt.query_map(params![file_id], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    }) {
        Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
        Err(_) => return false,
    };
    indexed_keys.sort();

    for indexed in &indexed_keys {
        if !proposed_keys.contains(indexed) {
            return false;
        }
    }
    true
}

/// Imports extracted from proposed (not-yet-written) file content.
pub struct ProposedImports {
    /// Workspace-internal resolved edges. For languages without proposed-edge
    /// support (dart), falls back to the file's currently indexed outgoing edges.
    pub edges: Vec<(i64, i64)>,
    /// External `(from_path, crate_name, is_test)` imports for external-crate
    /// constraints. Unlike `edges`, the test flag is carried through rather than
    /// dropped: the parser has already computed it, so honouring per-constraint
    /// `include_tests` here costs nothing (sutra/294).
    pub externals: Vec<(String, String, bool)>,
}

pub fn extract_proposed_imports(
    conn: &Connection,
    project_root: &Path,
    rel_path: &str,
    file_id: i64,
    result: &ParseResult,
) -> Option<ProposedImports> {
    // The grammar parse_proposed routed the file to.
    let language = result.language.as_str();

    let layout = if language == "rust" {
        Some(crate::rust_imports::parse_workspace_layout(project_root))
    } else {
        None
    };
    let crate_names: Vec<&str> = layout
        .as_ref()
        .map(|l| l.all_crate_names())
        .unwrap_or_default();

    let mut externals = Vec::new();
    for import in &result.imports {
        if let Some(name) = crate::constraints::external::external_crate_of_import(
            &import.raw_path,
            language,
            &crate_names,
        ) {
            externals.push((rel_path.to_string(), name, import.is_test));
        }
    }

    let content_edges = if matches!(language, "rust" | "dart") {
        let path_to_id: HashMap<String, i64> = conn
            .prepare("SELECT path, id FROM files")
            .ok()?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })
            .ok()?
            .filter_map(|r| r.ok())
            .collect();
        let path_ids: HashMap<&str, i64> =
            path_to_id.iter().map(|(k, v)| (k.as_str(), *v)).collect();
        crate::import_edges::content_import_edges(
            project_root,
            rel_path,
            file_id,
            language,
            result,
            &path_ids,
            crate::import_edges::TestImports::Drop,
        )
    } else {
        None
    };
    let edges = match content_edges {
        Some(edges) => edges,
        None => conn
            .prepare(
                "SELECT file_id, resolved_file_id FROM imports \
                 WHERE file_id = ?1 AND resolved_file_id IS NOT NULL AND is_test = 0",
            )
            .and_then(|mut stmt| {
                stmt.query_map(params![file_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                    .collect()
            })
            .unwrap_or_default(),
    };

    Some(ProposedImports { edges, externals })
}

fn get_incoming_edges(conn: &Connection, file_id: i64) -> Vec<(i64, i64)> {
    conn.prepare(
        "SELECT file_id, resolved_file_id FROM imports \
         WHERE resolved_file_id = ?1 AND resolved_file_id IS NOT NULL AND is_test = 0",
    )
    .and_then(|mut stmt| {
        stmt.query_map(params![file_id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    })
    .unwrap_or_default()
}

/// The edit's import movement for `max_fan_in` attribution: the file's outgoing
/// edges on disk (base) against the proposed ones (head). Base comes from
/// running `extract_proposed_imports` over the on-disk content, the same
/// extractor that produced head, so an unchanged import never reads as added
/// merely because the index resolved it differently (the sutra/440 contract
/// review already keeps). A file absent on disk is new, so every importer it
/// contributes is added; one whose disk content won't parse yields no
/// attribution, and nothing blocks on fan-in.
fn proposed_import_delta(
    conn: &Connection,
    project_root: &Path,
    rel_path: &str,
    file_id: i64,
    proposed_outgoing: &[(i64, i64)],
) -> DiffImportEdges {
    let mut delta = DiffImportEdges::default();
    let on_disk = match std::fs::read_to_string(project_root.join(rel_path)) {
        Ok(content) => content,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            delta.added_ids.insert(file_id);
            return delta;
        }
        Err(_) => return delta,
    };
    let Some(base) =
        parse_proposed(&indexed_registry(conn), rel_path, &on_disk).and_then(|parsed| {
            extract_proposed_imports(conn, project_root, rel_path, file_id, &parsed)
        })
    else {
        return delta;
    };
    delta.base_edges.extend(base.edges);
    delta.head_edges.extend(proposed_outgoing.iter().copied());
    delta
}

pub fn check_proposed_file_constraints(
    conn: &Connection,
    project_root: &Path,
    rel_path: &str,
    file_id: i64,
    proposed_outgoing: &[(i64, i64)],
    proposed_externals: &[(String, String, bool)],
) -> CheckOutcome {
    let registry = indexed_registry(conn);
    let mut edges: Vec<(i64, i64)> = proposed_outgoing.to_vec();
    edges.extend(get_incoming_edges(conn, file_id));
    // The base-side extraction re-reads and re-parses the file on every edit;
    // only `max_fan_in` consumes it, so skip it when no such rule exists.
    let has_max_fan_in = crate::rules::load_rules(project_root).is_ok_and(|mut r| {
        r.all_constraints()
            .0
            .iter()
            .any(|c| matches!(c.kind, crate::rules::ConstraintKind::MaxFanIn { .. }))
    });
    let import_delta = if has_max_fan_in {
        proposed_import_delta(conn, project_root, rel_path, file_id, proposed_outgoing)
    } else {
        DiffImportEdges::default()
    };
    check::evaluate(
        &FactsSource::RawConn(conn),
        project_root,
        EvalScope::Edges {
            edges: &edges,
            import_delta: &import_delta,
            externals: proposed_externals,
        },
        &registry,
    )
    .unwrap_or_default()
}

/// Check a proposed Cargo.toml against external-crate constraints.
/// Manifests aren't indexed files, so this runs outside the edge machinery.
pub fn check_proposed_manifest(
    conn: &Connection,
    project_root: &Path,
    manifest_rel_path: &str,
    proposed_content: &str,
) -> CheckOutcome {
    check::check_manifest_raw(conn, project_root, manifest_rel_path, proposed_content)
        .unwrap_or_default()
}

/// Check a proposed pubspec.yaml against external-crate constraints.
pub fn check_proposed_pubspec(
    conn: &Connection,
    project_root: &Path,
    pubspec_rel_path: &str,
    proposed_content: &str,
) -> CheckOutcome {
    check::check_pubspec_raw(conn, project_root, pubspec_rel_path, proposed_content)
        .unwrap_or_default()
}

pub fn check_file_constraints(
    conn: &Connection,
    project_root: &Path,
    file_id: i64,
) -> CheckOutcome {
    let registry = indexed_registry(conn);
    check::evaluate(
        &FactsSource::RawConn(conn),
        project_root,
        EvalScope::SingleFile(file_id),
        &registry,
    )
    .unwrap_or_default()
}

pub fn format_constraint_deny(findings: &[&ConstraintFinding]) -> String {
    let mut reason = String::from("STOP: blocking constraint violation(s) detected. ");
    for (i, f) in findings.iter().enumerate() {
        if i > 0 {
            reason.push_str(" | ");
        }
        if let Some(name) = &f.constraint_name {
            reason.push_str(&format!("[{}] {}", name, f.detail));
        } else {
            reason.push_str(&f.detail);
        }
    }
    reason.push_str(". Run `sutra_review` for full details.");
    reason
}

/// Check proposed content against forbidden_pattern constraints using
/// introduced-only semantics: deny only if the match count increased
/// compared to the on-disk version. Waived symbols are excluded from
/// both counts. Only blocking rules are evaluated: an advisory hit here could
/// reach nothing but the hook's stderr, which the agent never sees, so
/// advisory (tier B) pattern rules are review-only (sutra/486, sutra/495).
pub fn check_proposed_patterns(
    conn: &Connection,
    project_root: &Path,
    rel_path: &str,
    proposed_content: &str,
) -> CheckOutcome {
    use crate::constraints::patterns::{check_forbidden_patterns, introduced_in_file};
    use crate::rules::{self, ConstraintKind};
    use crate::waivers;

    let registry = indexed_registry(conn);

    let mut loaded_rules = match rules::load_rules(project_root) {
        Ok(r) => r,
        Err(_) => return CheckOutcome::default(),
    };
    let (mut all_constraints, parse_errors) = loaded_rules.all_constraints();
    // Blocking patterns first (stable sort keeps their order) so they can be
    // checked as a prefix slice while `guard_waivers` still sees the full rule
    // set its cache-freshness marker is computed over (sutra/539).
    let is_blocking_pattern = |c: &rules::Constraint| {
        matches!(c.kind, ConstraintKind::ForbiddenPattern { .. })
            && c.severity == Severity::Blocking
    };
    all_constraints.sort_by_key(|c| !is_blocking_pattern(c));
    let blocking_len = all_constraints
        .iter()
        .take_while(|c| is_blocking_pattern(c))
        .count();
    let blocking = &all_constraints[..blocking_len];
    if blocking.is_empty() {
        return CheckOutcome {
            parse_errors,
            ..Default::default()
        };
    }

    let proposed_findings =
        check_forbidden_patterns(blocking, &[(rel_path, proposed_content)], &registry);
    if proposed_findings.is_empty() {
        return CheckOutcome {
            parse_errors,
            ..Default::default()
        };
    }

    // Same fresh-or-file resolution as evaluate_raw, so a waiver just added to
    // accepted.toml is honoured before a server pass reprojects it (sutra/459).
    // Fail-open to no waivers, as the DB read here always has.
    let constraint_waivers =
        crate::constraints::accepted::guard_waivers(conn, project_root, &all_constraints, |p| {
            p == rel_path
        })
        .unwrap_or_default();

    let (proposed_active, proposed_waived) =
        waivers::partition(proposed_findings, &constraint_waivers);

    if proposed_active.is_empty() {
        return CheckOutcome {
            waived: proposed_waived,
            parse_errors,
            ..Default::default()
        };
    }

    let disk_content = std::fs::read_to_string(project_root.join(rel_path)).unwrap_or_default();
    let disk_findings = check_forbidden_patterns(blocking, &[(rel_path, &disk_content)], &registry);
    let (disk_active, _) = waivers::partition(disk_findings, &constraint_waivers);

    // Multiset diff: each disk match cancels one proposed match with the same
    // (constraint_id, enclosing_symbol, snippet), then leftovers cancel by
    // (constraint_id, snippet) between vanished and newly appeared symbols, so a
    // rename does not re-introduce the matches inside it (sutra/472). Justified
    // proposed matches spend disk budget first so an unjustified twin cannot
    // inherit it (sutra/489).
    let justified: Vec<&ConstraintFinding> = proposed_waived
        .iter()
        .filter(|w| w.waived_by == waivers::JUSTIFIED_BY)
        .map(|w| &w.finding)
        .collect();
    let introduced = introduced_in_file(
        proposed_active,
        &justified,
        &disk_active,
        rel_path,
        &disk_content,
        proposed_content,
        &registry,
    );

    CheckOutcome {
        active: introduced,
        waived: proposed_waived,
        parse_errors,
        ..Default::default()
    }
}

pub fn format_pattern_deny(findings: &[&ConstraintFinding]) -> String {
    let mut reason = format!(
        "STOP: {} new forbidden-pattern match(es) introduced. ",
        findings.len()
    );
    for (i, f) in findings.iter().enumerate() {
        if i > 0 {
            reason.push_str(" | ");
        }
        let name = f.constraint_name.as_deref().unwrap_or("forbidden_pattern");
        let provenance = f
            .provenance
            .as_deref()
            .map(|p| format!(" ({p})"))
            .unwrap_or_default();
        reason.push_str(&format!(
            "{name}{provenance} at {}{}",
            f.from_path,
            f.line.map(|l| format!(":{l}")).unwrap_or_default(),
        ));
        if let Some(snippet) = &f.snippet {
            reason.push_str(&format!(": {snippet}"));
        }
    }
    // A rule with a `justify` marker waives at the site, with its reason next to
    // the code (sutra/486); a central waiver is the escape only for rules without
    // one.
    let mut markers: Vec<&str> = findings
        .iter()
        .filter_map(|f| f.justify_marker.as_deref())
        .collect();
    markers.sort_unstable();
    markers.dedup();
    if !markers.is_empty() {
        let examples: Vec<String> = markers.iter().map(|m| format!("`{m} <reason>`")).collect();
        reason.push_str(&format!(
            ". Fix the site if the error must surface. If silence is correct here, \
             justify it in place: a comment {} on the matched line or in the comment \
             lines directly above it, saying why. Review lists every justification \
             with its reason",
            examples.join(" / "),
        ));
    }
    if findings.iter().any(|f| f.justify_marker.is_none()) {
        reason.push_str(
            ". If this use is intentional and justified, waive for this symbol via \
             `sutra_constraints action=waive` with a rationale explaining why. \
             Otherwise restructure to avoid the pattern",
        );
    }
    reason.push('.');
    reason
}

// ---------------------------------------------------------------------------
// Ratchet guard: rules.toml edits
// ---------------------------------------------------------------------------

pub struct RatchetViolation {
    pub constraint_id: String,
    pub name: Option<String>,
    pub rendered_description: String,
    pub kind: RatchetViolationKind,
}

pub enum RatchetViolationKind {
    Deleted,
    SeverityLowered { floor: String, proposed: String },
}

pub fn check_proposed_rules_ratchet(
    conn: &Connection,
    proposed_content: &str,
) -> Vec<RatchetViolation> {
    let mut parsed = match rules::parse_rules(proposed_content) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };

    let (constraints, _errors) = parsed.all_constraints();
    let proposed: HashMap<&str, Severity> = constraints
        .iter()
        .map(|c| (c.id.as_ref(), c.severity))
        .collect();

    let mut stmt = match conn.prepare(
        "SELECT constraint_id, name, rendered_description, severity_floor \
         FROM constraint_ratchets WHERE released_at IS NULL",
    ) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };

    let rows: Vec<(String, Option<String>, String, String)> = stmt
        .query_map([], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })
        .and_then(|iter| iter.collect())
        .unwrap_or_default();

    let mut violations = Vec::new();
    for (cid, name, desc, floor_str) in rows {
        match proposed.get(cid.as_str()) {
            None => violations.push(RatchetViolation {
                constraint_id: cid,
                name,
                rendered_description: desc,
                kind: RatchetViolationKind::Deleted,
            }),
            Some(&sev) => {
                let floor_ord = Severity::from_str_lossy(&floor_str)
                    .map(|s| s.ordinal())
                    .unwrap_or(0);
                if sev.ordinal() < floor_ord {
                    violations.push(RatchetViolation {
                        constraint_id: cid,
                        name,
                        rendered_description: desc,
                        kind: RatchetViolationKind::SeverityLowered {
                            floor: floor_str,
                            proposed: sev.as_str().to_string(),
                        },
                    });
                }
            }
        }
    }
    violations
}

pub fn format_ratchet_deny(violations: &[RatchetViolation]) -> String {
    let mut reason =
        String::from("STOP: cannot weaken ratcheted constraint(s) via rules.toml edit. ");
    for (i, v) in violations.iter().enumerate() {
        if i > 0 {
            reason.push_str(" | ");
        }
        let label = v.name.as_deref().unwrap_or(&v.constraint_id);
        match &v.kind {
            RatchetViolationKind::Deleted => {
                reason.push_str(&format!(
                    "[{label}] deleted \u{2014} {}",
                    v.rendered_description
                ));
            }
            RatchetViolationKind::SeverityLowered { floor, proposed } => {
                reason.push_str(&format!(
                    "[{label}] severity lowered from {floor} to {proposed} \u{2014} {}",
                    v.rendered_description
                ));
            }
        }
    }
    reason.push_str(
        ". A human must run `sutra ratchet release <id> --rationale \"...\"` first. \
         To strengthen a ratcheted constraint (e.g. widen scope): release the old ID, \
         then add the replacement.",
    );
    reason
}

/// Advisory parse-error surfacing for the guard's `rules.toml` edit path.
///
/// The ratchet check ([`check_proposed_rules_ratchet`]) parses the proposed
/// rules and discards the `all_constraints` parse errors. Those errors (removed
/// `[conventions]` block, unknown constraint kind, invalid glob, ...) otherwise
/// only surface later through the MCP tools. This returns them as rendered
/// warning strings so the edit path can advise — not deny — at edit time.
///
/// A top-level TOML parse failure yields no per-constraint errors here; that is
/// intentional, mirroring the ratchet check which also bails silently on
/// unparseable content rather than blocking an edit-in-progress.
pub fn proposed_rules_parse_errors(proposed_content: &str) -> Vec<String> {
    let mut parsed = match rules::parse_rules(proposed_content) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    let (_constraints, errors) = parsed.all_constraints();
    errors
        .into_iter()
        .map(|e| match e.name {
            Some(name) => format!("[{name}] {}", e.error),
            None => e.error,
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Install / uninstall
// ---------------------------------------------------------------------------

fn home_dir() -> Option<PathBuf> {
    std::env::var("HOME").ok().map(PathBuf::from)
}

fn claude_settings_path() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let home = home_dir().ok_or("cannot determine home directory")?;
    Ok(home.join(".claude").join("settings.json"))
}

fn find_guard_binary() -> Result<PathBuf, Box<dyn std::error::Error>> {
    let candidates = [
        home_dir().map(|h| h.join(".cargo/bin/sutra-guard")),
        Some(PathBuf::from("/usr/local/bin/sutra-guard")),
        home_dir().map(|h| h.join(".local/bin/sutra-guard")),
    ];
    for candidate in candidates.into_iter().flatten() {
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    if let Ok(output) = std::process::Command::new("which")
        .arg("sutra-guard")
        .output()
        && output.status.success()
    {
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !path.is_empty() {
            return Ok(PathBuf::from(path));
        }
    }
    Err("sutra-guard binary not found. Run: cargo install --path . --bin sutra-guard".into())
}

pub fn install() -> Result<(), Box<dyn std::error::Error>> {
    let guard_bin = find_guard_binary()?;
    let settings_path = claude_settings_path()?;

    let mut settings = if settings_path.exists() {
        let raw = std::fs::read_to_string(&settings_path)?;
        serde_json::from_str::<serde_json::Value>(&raw)?
    } else {
        serde_json::json!({})
    };

    let hooks = settings
        .as_object_mut()
        .unwrap()
        .entry("hooks")
        .or_insert_with(|| serde_json::json!({}))
        .as_object_mut()
        .unwrap();

    for event in &["PreToolUse", "SessionStart"] {
        if let Some(arr) = hooks.get_mut(*event).and_then(|v| v.as_array_mut()) {
            arr.retain(|entry| {
                let cmd = entry
                    .pointer("/hooks/0/command")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                !cmd.contains("qartez")
            });
        }
    }

    let guard_str = guard_bin.to_string_lossy().to_string();

    let routing_hook = serde_json::json!({
        "matcher": "Glob|Grep",
        "hooks": [{ "type": "command", "command": &guard_str, "timeout": 3000 }]
    });
    let mod_hook = serde_json::json!({
        "matcher": "Edit|Write|MultiEdit",
        "hooks": [{ "type": "command", "command": &guard_str, "timeout": 3000 }]
    });

    let pre_tool = hooks
        .entry("PreToolUse")
        .or_insert_with(|| serde_json::json!([]))
        .as_array_mut()
        .unwrap();

    pre_tool.retain(|entry| {
        let cmd = entry
            .pointer("/hooks/0/command")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        !cmd.contains("sutra-guard")
    });

    pre_tool.push(routing_hook);
    pre_tool.push(mod_hook);

    if let Some(parent) = settings_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&settings_path, serde_json::to_string_pretty(&settings)?)?;

    println!("Installed sutra-guard hooks to {}", settings_path.display());
    println!("Guard binary: {guard_str}");
    println!("Removed any existing qartez hooks.");
    Ok(())
}

pub fn uninstall() -> Result<(), Box<dyn std::error::Error>> {
    let settings_path = claude_settings_path()?;
    if !settings_path.exists() {
        println!("No settings file found at {}", settings_path.display());
        return Ok(());
    }

    let raw = std::fs::read_to_string(&settings_path)?;
    let mut settings: serde_json::Value = serde_json::from_str(&raw)?;

    if let Some(hooks) = settings.pointer_mut("/hooks")
        && let Some(pre_tool) = hooks
            .pointer_mut("/PreToolUse")
            .and_then(|v| v.as_array_mut())
    {
        pre_tool.retain(|entry| {
            let cmd = entry
                .pointer("/hooks/0/command")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            !cmd.contains("sutra-guard")
        });
    }

    std::fs::write(&settings_path, serde_json::to_string_pretty(&settings)?)?;
    println!("Removed sutra-guard hooks from {}", settings_path.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constraints::FindingDelta;
    use crate::parser::adapter::default_registry;
    use crate::rules::Severity;

    #[test]
    fn parse_proposed_extracts_imports_beyond_rust_and_dart() {
        let py = parse_proposed(
            &default_registry(),
            "app/models.py",
            "import os\nfrom django.db import models\n",
        )
        .expect("python content should parse");
        let py_imports: Vec<&str> = py.imports.iter().map(|i| i.raw_path.as_str()).collect();
        assert!(
            py_imports.iter().any(|i| i.contains("django")),
            "expected a django import, got {py_imports:?}"
        );

        let ts = parse_proposed(
            &default_registry(),
            "web/app.ts",
            "import { z } from 'zod';\n",
        )
        .expect("typescript content should parse");
        let ts_imports: Vec<&str> = ts.imports.iter().map(|i| i.raw_path.as_str()).collect();
        assert!(
            ts_imports.iter().any(|i| i.contains("zod")),
            "expected a zod import, got {ts_imports:?}"
        );
    }

    fn surfaced(id: &str, text: &str) -> crate::lessons::SurfacedLesson {
        crate::lessons::SurfacedLesson {
            id: id.into(),
            text: text.into(),
            verified: true,
            confidence: 1,
            project_origin: None,
            created_at: "2026-01-01".into(),
            stale: None,
            specificity: 0,
            match_kind: None,
        }
    }

    fn surfaced_unverified(id: &str, text: &str) -> crate::lessons::SurfacedLesson {
        crate::lessons::SurfacedLesson {
            verified: false,
            ..surfaced(id, text)
        }
    }

    #[test]
    fn advisory_caps_verified_and_counts_both_omission_sources() {
        // 4 verified matched here + 3 already dropped at the store's own cap.
        let found = crate::lessons::ContextLessons {
            lessons: (0..4).map(|i| surfaced(&i.to_string(), "note")).collect(),
            omitted: 3,
        };
        let (out, _shown) = format_lesson_advisory(&found, "src/x.rs");
        assert_eq!(out.matches("- note [").count(), GUARD_LESSON_CAP);
        // 3 from the store + 2 dropped by the tighter per-write cap.
        assert!(out.contains("(5 more matched"), "{out}");
        assert!(out.contains("sutra_lessons(file=\"src/x.rs\")"), "{out}");
        assert!(!out.contains("more unverified"), "{out}");
    }

    #[test]
    fn advisory_omits_more_line_when_nothing_dropped() {
        let found = crate::lessons::ContextLessons {
            lessons: vec![surfaced("a", "only")],
            omitted: 0,
        };
        let (out, _shown) = format_lesson_advisory(&found, "src/x.rs");
        assert!(!out.contains("more matched"), "{out}");
        assert!(!out.contains("more unverified"), "{out}");
    }

    #[test]
    fn advisory_shows_one_unverified_hypothesis_and_points_to_the_rest() {
        // One verified fills a slot; a single unverified hypothesis takes the
        // other; the remaining two unverified are pointed at, not shown.
        let found = crate::lessons::ContextLessons {
            lessons: vec![
                surfaced("v", "verified note"),
                surfaced_unverified("h1", "hypothesis one"),
                surfaced_unverified("h2", "hypothesis two"),
                surfaced_unverified("h3", "hypothesis three"),
            ],
            omitted: 0,
        };
        let (out, _shown) = format_lesson_advisory(&found, "lib/calc.dart");
        assert!(out.contains("- verified note [v]"), "{out}");
        assert!(out.contains("- hypothesis one [h1]"), "{out}");
        assert!(!out.contains("[h2]") && !out.contains("[h3]"), "{out}");
        assert!(
            out.contains(
                "(2 more unverified — `sutra_lessons(file=\"lib/calc.dart\", verified=false)`"
            ),
            "{out}"
        );
    }

    #[test]
    fn advisory_verified_fill_cap_suppresses_all_unverified_with_pointer() {
        // Cap is filled by verified matches, so no hypothesis is shown — but
        // the unverified ones are still discoverable via the pointer.
        let found = crate::lessons::ContextLessons {
            lessons: vec![
                surfaced("v1", "verified one"),
                surfaced("v2", "verified two"),
                surfaced_unverified("h1", "hypothesis one"),
                surfaced_unverified("h2", "hypothesis two"),
            ],
            omitted: 0,
        };
        let (out, _shown) = format_lesson_advisory(&found, "src/x.rs");
        let shown = out.lines().filter(|l| l.starts_with("- ")).count();
        assert_eq!(shown, GUARD_LESSON_CAP, "{out}");
        assert!(!out.contains("hypothesis"), "{out}");
        assert!(out.contains("(2 more unverified"), "{out}");
    }

    #[test]
    fn advisory_shows_only_top_unverified_when_no_verified_exist() {
        // The ayanamsa case (sutra/331): nothing verified on the file, several
        // unverified. Exactly one hypothesis shows; the rest are pointed at, and
        // there is no verified "more matched" line.
        let found = crate::lessons::ContextLessons {
            lessons: vec![
                surfaced_unverified("h1", "hypothesis one"),
                surfaced_unverified("h2", "hypothesis two"),
                surfaced_unverified("h3", "hypothesis three"),
            ],
            omitted: 0,
        };
        let (out, _shown) = format_lesson_advisory(&found, "lib/ayanamsa_catalog.dart");
        let shown = out.lines().filter(|l| l.starts_with("- ")).count();
        assert_eq!(shown, 1, "{out}");
        assert!(out.contains("- hypothesis one [h1]"), "{out}");
        assert!(out.contains("(2 more unverified"), "{out}");
        assert!(!out.contains("more matched"), "{out}");
    }

    #[test]
    fn advisory_returns_ids_of_lessons_actually_shown() {
        // The returned ids drive session dedup, so they must be exactly the
        // rendered list items — never the pointed-at "more" lessons.
        let found = crate::lessons::ContextLessons {
            lessons: vec![
                surfaced("v", "verified note"),
                surfaced_unverified("h1", "hypothesis one"),
                surfaced_unverified("h2", "hypothesis two"),
            ],
            omitted: 0,
        };
        let (out, shown) = format_lesson_advisory(&found, "src/x.rs");
        assert_eq!(shown, vec!["v", "h1"]);
        assert!(out.contains("[v]") && out.contains("[h1]"), "{out}");
        assert!(!out.contains("[h2]"), "{out}");
    }

    fn seed_file_lesson(db_dir: &std::path::Path, file_anchor: &str) -> String {
        let db = crate::lessons::LessonsDb::open(db_dir).unwrap();
        // `project_origin: None` so the lesson surfaces regardless of the
        // (arbitrary) project name derived from `project_root`.
        db.store(&crate::lessons::StoreLessonParams {
            text: "greenfield lesson",
            anchors: &[(crate::lessons::AnchorKind::File, file_anchor)],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap()
    }

    #[test]
    fn session_dedup_suppresses_second_emit_in_same_session() {
        let dir = tempfile::tempdir().unwrap();
        let id = seed_file_lesson(dir.path(), "src/foo.rs");
        let conn = Connection::open_in_memory().unwrap();
        let root = std::path::Path::new("/tmp/proj");

        let first =
            lessons_for_proposed_in(&conn, dir.path(), root, "src/foo.rs", None, &[], Some("s1"));
        assert!(
            first.as_deref().is_some_and(|n| n.contains(&id)),
            "first edit should surface the lesson"
        );

        let second =
            lessons_for_proposed_in(&conn, dir.path(), root, "src/foo.rs", None, &[], Some("s1"));
        assert!(second.is_none(), "same session must not re-surface it");
    }

    #[test]
    fn session_dedup_is_scoped_per_session() {
        let dir = tempfile::tempdir().unwrap();
        seed_file_lesson(dir.path(), "src/foo.rs");
        let conn = Connection::open_in_memory().unwrap();
        let root = std::path::Path::new("/tmp/proj");

        assert!(
            lessons_for_proposed_in(&conn, dir.path(), root, "src/foo.rs", None, &[], Some("s1"))
                .is_some()
        );
        // A different session starts with a clean slate.
        assert!(
            lessons_for_proposed_in(&conn, dir.path(), root, "src/foo.rs", None, &[], Some("s2"))
                .is_some()
        );
    }

    #[test]
    fn missing_session_id_disables_dedup() {
        let dir = tempfile::tempdir().unwrap();
        seed_file_lesson(dir.path(), "src/foo.rs");
        let conn = Connection::open_in_memory().unwrap();
        let root = std::path::Path::new("/tmp/proj");

        // No session id → old behaviour: every edit re-surfaces.
        assert!(
            lessons_for_proposed_in(&conn, dir.path(), root, "src/foo.rs", None, &[], None)
                .is_some()
        );
        assert!(
            lessons_for_proposed_in(&conn, dir.path(), root, "src/foo.rs", None, &[], None)
                .is_some()
        );
    }

    #[test]
    fn edit_touched_symbols_narrows_to_the_edited_span() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let rel = "src/foo.rs";
        let current = "fn alpha() {\n    let x = 1;\n}\n\nfn beta() {\n    let y = 2;\n}\n";
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join(rel), current).unwrap();

        // A targeted edit inside alpha's body names alpha and not beta, even
        // though beta lives in the same file — the precision a whole-file file
        // anchor cannot give (sutra/351).
        let edit = ToolInput {
            file_path: Some(rel.into()),
            old_string: Some("let x = 1;".into()),
            new_string: Some("let x = 42;".into()),
            content: None,
        };
        let proposed = build_proposed_content(&edit, root, rel).unwrap();
        let parsed = parse_proposed(&default_registry(), rel, &proposed).unwrap();
        let touched = edit_touched_symbols(&edit, root, rel, &parsed);
        assert!(
            touched.iter().any(|s| s.contains("alpha")),
            "edited symbol should be named: {touched:?}"
        );
        assert!(
            !touched.iter().any(|s| s.contains("beta")),
            "untouched sibling must not be named: {touched:?}"
        );

        // A full-content write has no sub-file region — every symbol is in play.
        let write = ToolInput {
            file_path: Some(rel.into()),
            old_string: None,
            new_string: None,
            content: Some(current.into()),
        };
        let parsed_all = parse_proposed(&default_registry(), rel, current).unwrap();
        let all = edit_touched_symbols(&write, root, rel, &parsed_all);
        assert!(
            all.iter().any(|s| s.contains("alpha")) && all.iter().any(|s| s.contains("beta")),
            "a full write should name every symbol: {all:?}"
        );
    }

    fn seed_symbol_lesson(db_dir: &std::path::Path, symbol: &str) -> String {
        let db = crate::lessons::LessonsDb::open(db_dir).unwrap();
        db.store(&crate::lessons::StoreLessonParams {
            text: "symbol lesson",
            anchors: &[(crate::lessons::AnchorKind::Symbol, symbol)],
            categories: &[],
            source_task_ids: &[],
            project_origin: None,
        })
        .unwrap()
    }

    #[test]
    fn symbol_anchored_lesson_surfaces_only_for_touched_symbol() {
        let dir = tempfile::tempdir().unwrap();
        let id = seed_symbol_lesson(dir.path(), "alpha");
        let conn = Connection::open_in_memory().unwrap();
        let root = std::path::Path::new("/tmp/proj");
        let parsed = parse_proposed(
            &default_registry(),
            "src/foo.rs",
            "fn alpha() {}\nfn beta() {}\n",
        )
        .unwrap();

        // Touching alpha surfaces the alpha-anchored lesson through the guard.
        let hit = lessons_for_proposed_in(
            &conn,
            dir.path(),
            root,
            "src/foo.rs",
            Some(&parsed),
            &["alpha"],
            None,
        );
        assert!(
            hit.as_deref().is_some_and(|n| n.contains(&id)),
            "alpha-anchored lesson should surface when the edit touches alpha"
        );

        // Touching only a sibling in the same file must not surface it.
        let miss = lessons_for_proposed_in(
            &conn,
            dir.path(),
            root,
            "src/foo.rs",
            Some(&parsed),
            &["beta"],
            None,
        );
        assert!(
            miss.is_none(),
            "a sibling-symbol edit must not surface the alpha lesson"
        );
    }

    #[test]
    fn advisory_never_denies() {
        let json = render_advisory_stdout("note", Some("PreToolUse")).unwrap();
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], "note");
        assert!(v["hookSpecificOutput"]["permissionDecision"].is_null());
        assert!(v["decision"].is_null());
    }

    #[test]
    fn additive_append() {
        let input = ToolInput {
            file_path: Some("src/lib.rs".into()),
            old_string: Some("pub mod rest;\npub mod rules;".into()),
            new_string: Some("pub mod rest;\npub mod rules;\npub mod tools;".into()),
            content: None,
        };
        assert!(is_additive_edit(&input));
    }

    #[test]
    fn modification_not_additive() {
        let input = ToolInput {
            file_path: Some("src/lib.rs".into()),
            old_string: Some("pub mod rest;".into()),
            new_string: Some("pub mod router;".into()),
            content: None,
        };
        assert!(!is_additive_edit(&input));
    }

    #[test]
    fn write_tool_not_additive() {
        let input = ToolInput {
            file_path: Some("src/lib.rs".into()),
            old_string: None,
            new_string: None,
            content: Some("full file content".into()),
        };
        assert!(!is_additive_edit(&input));
    }

    #[test]
    fn pure_suffix_append() {
        let input = ToolInput {
            file_path: Some("src/lib.rs".into()),
            old_string: Some("use foo;\n".into()),
            new_string: Some("use foo;\nuse bar;\n".into()),
            content: None,
        };
        assert!(is_additive_edit(&input));
    }

    fn make_finding(severity: Severity) -> ConstraintFinding {
        ConstraintFinding {
            constraint_id: "abc12345".into(),
            constraint_name: Some("no-tools-daemon".into()),
            constraint_kind: "forbidden_dep".into(),
            severity,
            provenance: None,
            from_path: "src/tools/foo.rs".into(),
            to_path: "src/daemon.rs".into(),
            component_context: None,
            detail:
                "forbidden: src/tools/foo.rs -> src/daemon.rs (rule: src/tools/* -> src/daemon.rs)"
                    .into(),
            delta: FindingDelta::Unknown,
            line: None,
            snippet: None,
            enclosing_symbol: None,
            justification: None,
            justify_marker: None,
        }
    }

    #[test]
    fn blocking_active_produces_deny() {
        let outcome = CheckOutcome {
            active: vec![make_finding(Severity::Blocking)],
            ..Default::default()
        };
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert_eq!(blocking.len(), 1);
        let reason = format_constraint_deny(&blocking);
        assert!(reason.contains("STOP"));
        assert!(reason.contains("no-tools-daemon"));
    }

    #[test]
    fn advisory_does_not_block() {
        let outcome = CheckOutcome {
            active: vec![make_finding(Severity::Advisory)],
            ..Default::default()
        };
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert!(blocking.is_empty());
    }

    #[test]
    fn informational_does_not_block() {
        let outcome = CheckOutcome {
            active: vec![make_finding(Severity::Informational)],
            ..Default::default()
        };
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert!(blocking.is_empty());
    }

    #[test]
    fn waived_blocking_does_not_block() {
        use crate::waivers::Waived;
        let outcome = CheckOutcome {
            waived: vec![Waived {
                finding: make_finding(Severity::Blocking),
                rationale: "accepted".into(),
                waived_by: "josh".into(),
            }],
            ..Default::default()
        };
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert!(blocking.is_empty());
    }

    #[test]
    fn mixed_severities_only_blocking_blocks() {
        use crate::waivers::Waived;
        let outcome = CheckOutcome {
            active: vec![
                make_finding(Severity::Blocking),
                make_finding(Severity::Advisory),
                make_finding(Severity::Informational),
            ],
            waived: vec![Waived {
                finding: make_finding(Severity::Blocking),
                rationale: "accepted".into(),
                waived_by: "josh".into(),
            }],
            ..Default::default()
        };
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert_eq!(blocking.len(), 1);
        let advisory: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity != Severity::Blocking)
            .collect();
        assert_eq!(advisory.len(), 2);
    }

    #[test]
    fn check_file_constraints_empty_without_rules() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE imports (file_id INTEGER, resolved_file_id INTEGER, is_test INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE components (id TEXT, name TEXT, prior_paths TEXT, dissolved_at TEXT);
             CREATE TABLE constraint_waivers (id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, file_path TEXT, symbol_qualified_name TEXT, rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '');",
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let outcome = check_file_constraints(&conn, dir.path(), 1);
        assert!(outcome.active.is_empty());
    }

    #[test]
    fn check_file_constraints_finds_violation() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE imports (file_id INTEGER, resolved_file_id INTEGER, is_test INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE components (id TEXT, name TEXT, prior_paths TEXT, dissolved_at TEXT);
             CREATE TABLE constraint_waivers (id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, file_path TEXT, symbol_qualified_name TEXT, rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '');
             INSERT INTO files VALUES (1, 'src/tools/review.rs');
             INSERT INTO files VALUES (2, 'src/daemon.rs');
             INSERT INTO imports (file_id, resolved_file_id) VALUES (1, 2);",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".sutra");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("rules.toml"),
            r#"
[[constraint]]
kind = "forbidden_dep"
from = "src/tools/*"
to = "src/daemon.rs"
severity = "blocking"
name = "no-tools-daemon"
"#,
        )
        .unwrap();

        let outcome = check_file_constraints(&conn, dir.path(), 1);
        assert_eq!(outcome.active.len(), 1);
        assert_eq!(outcome.active[0].severity, Severity::Blocking);
        assert_eq!(
            outcome.active[0].constraint_name.as_deref(),
            Some("no-tools-daemon")
        );
    }

    #[test]
    fn check_file_constraints_respects_waivers() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE imports (file_id INTEGER, resolved_file_id INTEGER, is_test INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE components (id TEXT, name TEXT, prior_paths TEXT, dissolved_at TEXT);
             CREATE TABLE constraint_waivers (id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, file_path TEXT, symbol_qualified_name TEXT, rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '');
             INSERT INTO files VALUES (1, 'src/tools/review.rs');
             INSERT INTO files VALUES (2, 'src/daemon.rs');
             INSERT INTO imports (file_id, resolved_file_id) VALUES (1, 2);",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".sutra");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("rules.toml"),
            r#"
[[constraint]]
kind = "forbidden_dep"
from = "src/tools/*"
to = "src/daemon.rs"
severity = "blocking"
name = "no-tools-daemon"
"#,
        )
        .unwrap();

        // First, without waivers
        let outcome = check_file_constraints(&conn, dir.path(), 1);
        assert_eq!(outcome.active.len(), 1);

        // Waivers now live in .sutra/accepted.toml (sutra/303/308), keyed by
        // constraint NAME. The guard's read-only conn cannot reproject the cache,
        // so with a stale/absent marker it resolves the waiver straight from this
        // file — the same one a server review projects from (guard predicts audit).
        std::fs::write(
            dir.path().join(".sutra/accepted.toml"),
            "[[waiver]]\nconstraint = \"no-tools-daemon\"\nfile = \"src/tools/review.rs\"\n\
             rationale = \"accepted\"\nby = \"test\"\n",
        )
        .unwrap();

        let outcome = check_file_constraints(&conn, dir.path(), 1);
        assert!(outcome.active.is_empty());
        assert_eq!(outcome.waived.len(), 1);
    }

    #[test]
    fn check_file_constraints_advisory_severity() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE imports (file_id INTEGER, resolved_file_id INTEGER, is_test INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE components (id TEXT, name TEXT, prior_paths TEXT, dissolved_at TEXT);
             CREATE TABLE constraint_waivers (id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, file_path TEXT, symbol_qualified_name TEXT, rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '');
             INSERT INTO files VALUES (1, 'src/config.rs');
             INSERT INTO files VALUES (2, 'src/db/mod.rs');
             INSERT INTO imports (file_id, resolved_file_id) VALUES (2, 1);",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".sutra");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("rules.toml"),
            r#"
[[constraint]]
kind = "forbidden_dep"
from = "src/db/*"
to = "src/config.rs"
severity = "advisory"
name = "db-config-coupling"
"#,
        )
        .unwrap();

        // Query from file_id=1 (config.rs) — should find the incoming edge from db/mod.rs
        let outcome = check_file_constraints(&conn, dir.path(), 1);
        assert_eq!(outcome.active.len(), 1);
        assert_eq!(outcome.active[0].severity, Severity::Advisory);
    }

    fn setup_constraint_db() -> (Connection, tempfile::TempDir) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE imports (file_id INTEGER, resolved_file_id INTEGER, is_test INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE components (id TEXT, name TEXT, prior_paths TEXT, dissolved_at TEXT);
             CREATE TABLE constraint_waivers (id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, file_path TEXT, symbol_qualified_name TEXT, rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '');
             INSERT INTO files VALUES (1, 'src/tools/review.rs');
             INSERT INTO files VALUES (2, 'src/daemon.rs');
             INSERT INTO files VALUES (3, 'src/lib.rs');",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".sutra");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("rules.toml"),
            r#"
[[constraint]]
kind = "forbidden_dep"
from = "src/tools/*"
to = "src/daemon.rs"
severity = "blocking"
name = "no-tools-daemon"
"#,
        )
        .unwrap();

        (conn, dir)
    }

    #[test]
    fn proposed_violating_edit_denied() {
        let (conn, dir) = setup_constraint_db();
        let proposed_outgoing = vec![(1, 2)];
        let outcome = check_proposed_file_constraints(
            &conn,
            dir.path(),
            "src/edited.rs",
            1,
            &proposed_outgoing,
            &[],
        );
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert_eq!(blocking.len(), 1);
        assert_eq!(
            blocking[0].constraint_name.as_deref(),
            Some("no-tools-daemon")
        );
    }

    #[test]
    fn proposed_fixing_edit_allowed() {
        let (conn, dir) = setup_constraint_db();
        conn.execute_batch("INSERT INTO imports (file_id, resolved_file_id) VALUES (1, 2);")
            .unwrap();
        let proposed_outgoing = vec![(1, 3)];
        let outcome = check_proposed_file_constraints(
            &conn,
            dir.path(),
            "src/edited.rs",
            1,
            &proposed_outgoing,
            &[],
        );
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert!(blocking.is_empty());
    }

    #[test]
    fn proposed_unrelated_edit_to_violating_file_denied() {
        let (conn, dir) = setup_constraint_db();
        let proposed_outgoing = vec![(1, 2), (1, 3)];
        let outcome = check_proposed_file_constraints(
            &conn,
            dir.path(),
            "src/edited.rs",
            1,
            &proposed_outgoing,
            &[],
        );
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert_eq!(blocking.len(), 1);
    }

    #[test]
    fn waiver_on_target_does_not_suppress() {
        let (conn, dir) = setup_constraint_db();
        let proposed_outgoing = vec![(1, 2)];
        let outcome = check_proposed_file_constraints(
            &conn,
            dir.path(),
            "src/edited.rs",
            1,
            &proposed_outgoing,
            &[],
        );
        assert_eq!(outcome.active.len(), 1);
        let constraint_id = std::sync::Arc::clone(&outcome.active[0].constraint_id);

        // Waiver on the TARGET file (daemon.rs), not the source
        conn.execute(
            "INSERT INTO constraint_waivers (constraint_id, file_path, rationale, waived_by) VALUES (?1, 'src/daemon.rs', 'accepted', 'test')",
            params![constraint_id],
        )
        .unwrap();

        let outcome = check_proposed_file_constraints(
            &conn,
            dir.path(),
            "src/edited.rs",
            1,
            &proposed_outgoing,
            &[],
        );
        assert_eq!(
            outcome.active.len(),
            1,
            "waiver on target should not suppress with from-only rule"
        );
        assert!(outcome.waived.is_empty());
    }

    #[test]
    fn waiver_on_source_does_suppress() {
        let (conn, dir) = setup_constraint_db();
        let proposed_outgoing = vec![(1, 2)];
        let outcome = check_proposed_file_constraints(
            &conn,
            dir.path(),
            "src/edited.rs",
            1,
            &proposed_outgoing,
            &[],
        );
        assert_eq!(outcome.active.len(), 1);

        // Waiver on the SOURCE file (tools/review.rs), in .sutra/accepted.toml —
        // the file-authoritative source the guard resolves from (sutra/303/308).
        std::fs::write(
            dir.path().join(".sutra/accepted.toml"),
            "[[waiver]]\nconstraint = \"no-tools-daemon\"\nfile = \"src/tools/review.rs\"\n\
             rationale = \"accepted\"\nby = \"test\"\n",
        )
        .unwrap();

        let outcome = check_proposed_file_constraints(
            &conn,
            dir.path(),
            "src/edited.rs",
            1,
            &proposed_outgoing,
            &[],
        );
        assert!(outcome.active.is_empty());
        assert_eq!(outcome.waived.len(), 1);
    }

    // --- external-crate constraints ---

    fn setup_external_db() -> (Connection, tempfile::TempDir) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE imports (file_id INTEGER, imported_path TEXT, resolved_file_id INTEGER, is_test INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT, language TEXT);
             CREATE TABLE components (id TEXT, name TEXT, prior_paths TEXT, dissolved_at TEXT);
             CREATE TABLE constraint_waivers (id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, file_path TEXT, symbol_qualified_name TEXT, rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '');
             INSERT INTO files VALUES (1, 'report/src/lib.rs', 'rust');
             INSERT INTO files VALUES (2, 'server/src/main.rs', 'rust');",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".sutra");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("rules.toml"),
            r#"
[[constraint]]
kind = "forbidden_external"
from = "report/**"
crates = ["axum", "sqlx"]
name = "report-stays-pure"

[[constraint]]
kind = "confined_external"
crates = ["tonic", "prost"]
allowed_in = ["quiver-client/**"]
name = "protos-confined"
"#,
        )
        .unwrap();

        (conn, dir)
    }

    #[test]
    fn proposed_external_import_denied() {
        let (conn, dir) = setup_external_db();
        let externals = vec![("report/src/lib.rs".to_string(), "axum".to_string(), false)];
        let outcome =
            check_proposed_file_constraints(&conn, dir.path(), "src/edited.rs", 1, &[], &externals);
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert_eq!(blocking.len(), 1);
        assert_eq!(
            blocking[0].constraint_name.as_deref(),
            Some("report-stays-pure")
        );
        assert_eq!(blocking[0].to_path, "crate:axum");
    }

    #[test]
    fn proposed_confined_external_denied_outside_allowed_paths() {
        let (conn, dir) = setup_external_db();
        let externals = vec![("server/src/main.rs".to_string(), "tonic".to_string(), false)];
        let outcome =
            check_proposed_file_constraints(&conn, dir.path(), "src/edited.rs", 2, &[], &externals);
        assert_eq!(outcome.active.len(), 1);
        assert_eq!(
            outcome.active[0].constraint_name.as_deref(),
            Some("protos-confined")
        );

        let allowed = vec![(
            "quiver-client/src/lib.rs".to_string(),
            "tonic".to_string(),
            false,
        )];
        let outcome =
            check_proposed_file_constraints(&conn, dir.path(), "src/edited.rs", 2, &[], &allowed);
        assert!(outcome.active.is_empty());
    }

    #[test]
    fn indexed_unresolved_external_found_in_single_file_check() {
        let (conn, dir) = setup_external_db();
        conn.execute_batch("INSERT INTO imports (file_id, imported_path, resolved_file_id) VALUES (1, 'sqlx::query', NULL);")
            .unwrap();
        let outcome = check_file_constraints(&conn, dir.path(), 1);
        assert_eq!(outcome.active.len(), 1);
        assert_eq!(outcome.active[0].to_path, "crate:sqlx");
    }

    #[test]
    fn external_waiver_suppresses() {
        let (conn, dir) = setup_external_db();
        let externals = vec![("report/src/lib.rs".to_string(), "axum".to_string(), false)];
        let outcome =
            check_proposed_file_constraints(&conn, dir.path(), "src/edited.rs", 1, &[], &externals);
        assert_eq!(outcome.active.len(), 1);

        // File-authoritative waiver keyed by constraint name (sutra/303/308).
        std::fs::write(
            dir.path().join(".sutra/accepted.toml"),
            "[[waiver]]\nconstraint = \"report-stays-pure\"\nfile = \"report/src/lib.rs\"\n\
             rationale = \"transition\"\nby = \"test\"\n",
        )
        .unwrap();

        let outcome =
            check_proposed_file_constraints(&conn, dir.path(), "src/edited.rs", 1, &[], &externals);
        assert!(outcome.active.is_empty());
        assert_eq!(outcome.waived.len(), 1);
    }

    #[test]
    fn proposed_manifest_dep_denied() {
        let (conn, dir) = setup_external_db();
        let manifest = "[dependencies]\ntonic = \"0.12\"\n";
        let outcome = check_proposed_manifest(&conn, dir.path(), "server/Cargo.toml", manifest);
        assert_eq!(outcome.active.len(), 1);
        assert!(outcome.active[0].detail.contains("manifest dependency"));

        let outcome =
            check_proposed_manifest(&conn, dir.path(), "quiver-client/Cargo.toml", manifest);
        assert!(outcome.active.is_empty());
    }

    /// Manifest checks resolve waivers fresh-or-file like evaluate_raw, so a
    /// waiver only in accepted.toml (cache never projected) is honoured (sutra/461).
    #[test]
    fn manifest_waiver_from_accepted_toml_with_stale_cache() {
        let (conn, dir) = setup_external_db();
        let manifest = "[dependencies]\ntonic = \"0.12\"\n";
        std::fs::write(
            dir.path().join(".sutra/accepted.toml"),
            "[[waiver]]\nconstraint = \"protos-confined\"\nfile = \"server/Cargo.toml\"\n\
             rationale = \"transition\"\nby = \"test\"\n",
        )
        .unwrap();

        let outcome = check_proposed_manifest(&conn, dir.path(), "server/Cargo.toml", manifest);
        assert!(outcome.active.is_empty());
        assert_eq!(outcome.waived.len(), 1);
    }

    #[test]
    fn external_targeting_member_surfaces_as_blocking_finding() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE imports (file_id INTEGER, imported_path TEXT, resolved_file_id INTEGER, is_test INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT, language TEXT);
             CREATE TABLE components (id TEXT, name TEXT, prior_paths TEXT, dissolved_at TEXT);
             CREATE TABLE constraint_waivers (id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, file_path TEXT, symbol_qualified_name TEXT, rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '');
             INSERT INTO files VALUES (1, 'server/src/main.rs', 'rust');",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".sutra");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("rules.toml"),
            r#"
[[constraint]]
kind = "forbidden_external"
from = "server/**"
crates = ["report"]
name = "bad-rule-targets-member"
"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"report\"]\n",
        )
        .unwrap();
        let member_dir = dir.path().join("report");
        std::fs::create_dir_all(&member_dir).unwrap();
        std::fs::write(
            member_dir.join("Cargo.toml"),
            "[package]\nname = \"report\"\n",
        )
        .unwrap();

        // Edges path (check_proposed_file_constraints)
        let outcome =
            check_proposed_file_constraints(&conn, dir.path(), "src/edited.rs", 1, &[], &[]);
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert_eq!(blocking.len(), 1);
        assert!(blocking[0].detail.contains("bad-rule-targets-member"));
        assert!(blocking[0].detail.contains("forbidden_dep"));

        // SingleFile path (check_file_constraints)
        let outcome = check_file_constraints(&conn, dir.path(), 1);
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert_eq!(blocking.len(), 1);
        assert!(blocking[0].detail.contains("bad-rule-targets-member"));
    }

    #[test]
    fn extract_proposed_imports_separates_internal_and_external() {
        let (conn, dir) = setup_external_db();
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"report\"\n",
        )
        .unwrap();
        let content = "use axum::Router;\nuse crate::render;\nuse std::fmt;\n\nfn f() {}\n";
        let parsed = parse_proposed(&default_registry(), "report/src/lib.rs", content).unwrap();
        let pi =
            extract_proposed_imports(&conn, dir.path(), "report/src/lib.rs", 1, &parsed).unwrap();
        let crates: Vec<&str> = pi.externals.iter().map(|(_, c, _)| c.as_str()).collect();
        assert!(crates.contains(&"axum"));
        assert!(crates.contains(&"std"));
        assert!(!crates.iter().any(|c| *c == "crate" || *c == "render"));
    }

    fn setup_dart_constraint_db() -> (Connection, tempfile::TempDir) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE imports (file_id INTEGER, resolved_file_id INTEGER, is_test INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE components (id TEXT, name TEXT, prior_paths TEXT, dissolved_at TEXT);
             CREATE TABLE constraint_waivers (id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, file_path TEXT, symbol_qualified_name TEXT, rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '');
             INSERT INTO files VALUES (1, 'lib/tabs/provider.dart');
             INSERT INTO files VALUES (2, 'lib/core/runner.dart');
             INSERT INTO files VALUES (3, 'lib/core/kernel.dart');",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".sutra");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("rules.toml"),
            r#"
[[constraint]]
kind = "forbidden_dep"
from = "lib/tabs/**"
to = "lib/core/runner.dart"
severity = "blocking"
name = "tabs-use-kernel-not-runner"
"#,
        )
        .unwrap();

        (conn, dir)
    }

    #[test]
    fn dart_proposed_fixing_edit_resolves_from_content() {
        let (conn, dir) = setup_dart_constraint_db();
        conn.execute_batch("INSERT INTO imports (file_id, resolved_file_id) VALUES (1, 2);")
            .unwrap();

        let proposed = "import '../core/kernel.dart';\n\nclass Provider {}\n";
        let parsed =
            parse_proposed(&default_registry(), "lib/tabs/provider.dart", proposed).unwrap();
        let pi = extract_proposed_imports(&conn, dir.path(), "lib/tabs/provider.dart", 1, &parsed)
            .unwrap();

        assert_eq!(pi.edges, vec![(1, 3)]);

        let outcome = check_proposed_file_constraints(
            &conn,
            dir.path(),
            "lib/tabs/provider.dart",
            1,
            &pi.edges,
            &pi.externals,
        );
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert!(blocking.is_empty(), "fixing edit should be allowed");
    }

    #[test]
    fn dart_proposed_preserving_violation_still_denied() {
        let (conn, dir) = setup_dart_constraint_db();

        let proposed = "import '../core/runner.dart';\n\nclass Provider {}\n";
        let parsed =
            parse_proposed(&default_registry(), "lib/tabs/provider.dart", proposed).unwrap();
        let pi = extract_proposed_imports(&conn, dir.path(), "lib/tabs/provider.dart", 1, &parsed)
            .unwrap();

        assert_eq!(pi.edges, vec![(1, 2)]);

        let outcome = check_proposed_file_constraints(
            &conn,
            dir.path(),
            "lib/tabs/provider.dart",
            1,
            &pi.edges,
            &pi.externals,
        );
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert_eq!(blocking.len(), 1, "preserving violation should be denied");
    }

    #[test]
    fn build_proposed_content_edit() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("src").join("foo.rs");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "use crate::bar;\nfn main() {}\n").unwrap();

        let input = ToolInput {
            file_path: Some(file.to_string_lossy().into()),
            old_string: Some("use crate::bar;".into()),
            new_string: Some("use crate::baz;".into()),
            content: None,
        };
        let result = build_proposed_content(&input, dir.path(), "src/foo.rs");
        assert_eq!(result.unwrap(), "use crate::baz;\nfn main() {}\n");
    }

    #[test]
    fn build_proposed_content_write() {
        let dir = tempfile::tempdir().unwrap();
        let input = ToolInput {
            file_path: Some("src/foo.rs".into()),
            old_string: None,
            new_string: None,
            content: Some("use crate::new_mod;\nfn main() {}\n".into()),
        };
        let result = build_proposed_content(&input, dir.path(), "src/foo.rs");
        assert_eq!(result.unwrap(), "use crate::new_mod;\nfn main() {}\n");
    }

    #[test]
    fn proposed_incoming_edge_still_checked() {
        let (conn, dir) = setup_constraint_db();
        // daemon.rs (file_id=2) has an incoming edge from tools/review.rs that violates
        conn.execute_batch("INSERT INTO imports (file_id, resolved_file_id) VALUES (1, 2);")
            .unwrap();
        // We're editing daemon.rs — proposed outgoing is clean, but incoming is violating
        let proposed_outgoing: Vec<(i64, i64)> = vec![];
        let outcome = check_proposed_file_constraints(
            &conn,
            dir.path(),
            "src/edited.rs",
            2,
            &proposed_outgoing,
            &[],
        );
        let blocking: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.severity == Severity::Blocking)
            .collect();
        assert_eq!(
            blocking.len(),
            1,
            "incoming violating edge should still block"
        );
    }

    // --- max_fan_in constraints ---

    /// A fan-in fixture on the live-graph schema. Each `(target, n)` in
    /// `importers` gets `n` importing files (ids 100+) in the imports table,
    /// while every `files.fan_in_files` stays 0: the rollup the incremental
    /// refresh leaves stale, which the guard must not read (sutra/456).
    fn fan_in_fixture(
        files: &[(i64, &str)],
        importers: &[(i64, i64)],
        rule: &str,
    ) -> (Connection, tempfile::TempDir) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE imports (file_id INTEGER, resolved_file_id INTEGER, is_test INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT, fan_in_files INTEGER DEFAULT 0);
             CREATE TABLE symbols (id INTEGER PRIMARY KEY, file_id INTEGER);
             CREATE TABLE refs (file_id INTEGER, target_symbol_id INTEGER, resolution_method TEXT);
             CREATE TABLE components (id TEXT, name TEXT, prior_paths TEXT, dissolved_at TEXT);
             CREATE TABLE constraint_waivers (id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, file_path TEXT, symbol_qualified_name TEXT, rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '');",
        )
        .unwrap();
        for (id, path) in files {
            conn.execute(
                "INSERT INTO files (id, path) VALUES (?1, ?2)",
                params![id, path],
            )
            .unwrap();
        }
        let mut next_importer = 100;
        for &(target, n) in importers {
            for _ in 0..n {
                conn.execute(
                    "INSERT INTO imports (file_id, resolved_file_id) VALUES (?1, ?2)",
                    params![next_importer, target],
                )
                .unwrap();
                next_importer += 1;
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".sutra");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(rules_dir.join("rules.toml"), rule).unwrap();
        (conn, dir)
    }

    const CONFIG_FAN_IN_RULE: &str = r#"
[[constraint]]
kind = "max_fan_in"
target = "src/config.rs"
threshold = 10
severity = "blocking"
name = "config-fan-in"
"#;

    #[test]
    fn max_fan_in_reads_live_importers_not_stale_rollup() {
        let (conn, dir) = fan_in_fixture(
            &[(1, "src/config.rs"), (2, "src/lib.rs")],
            &[(1, 15), (2, 3)],
            CONFIG_FAN_IN_RULE,
        );

        let outcome = check_file_constraints(&conn, dir.path(), 1);
        assert_eq!(outcome.active.len(), 1);
        let f = &outcome.active[0];
        assert_eq!(f.constraint_kind, "max_fan_in");
        assert!(f.detail.contains("fan-in is 15"), "{}", f.detail);
        assert!(f.detail.contains("threshold is 10"));
        // Editing the hub itself adds no importer to it: pre-existing drift
        // reports but can't block the edit.
        assert_eq!(f.severity, Severity::Informational);
        assert_eq!(f.delta, FindingDelta::PreExisting);
    }

    #[test]
    fn max_fan_in_counts_ref_edges_like_the_index() {
        let (conn, dir) = fan_in_fixture(&[(1, "src/config.rs")], &[(1, 10)], CONFIG_FAN_IN_RULE);
        // One more file reaches config only through a symbol reference, and a
        // self-reference must not count — the build_file_adjacency union. Nor
        // does a name-only binding (sutra/513).
        conn.execute_batch(
            "INSERT INTO symbols VALUES (7, 1);
             INSERT INTO refs VALUES (200, 7, 'global_fallback');
             INSERT INTO refs VALUES (1, 7, NULL);
             INSERT INTO refs VALUES (201, 7, 'name_only');",
        )
        .unwrap();

        let outcome = check_file_constraints(&conn, dir.path(), 1);
        assert_eq!(outcome.active.len(), 1);
        assert!(outcome.active[0].detail.contains("fan-in is 11"));
    }

    #[test]
    fn max_fan_in_below_threshold_no_finding() {
        let (conn, dir) = fan_in_fixture(&[(1, "src/config.rs")], &[(1, 5)], CONFIG_FAN_IN_RULE);
        let outcome = check_file_constraints(&conn, dir.path(), 1);
        assert!(outcome.active.is_empty());
    }

    #[test]
    fn max_fan_in_skips_test_file_importers_unless_included() {
        // sutra/560: 10 production importers plus two test files.
        let files = [
            (1, "src/config.rs"),
            (300, "tests/a.rs"),
            (301, "test/b_test.dart"),
        ];
        let add_tests = |conn: &Connection| {
            conn.execute_batch(
                "INSERT INTO imports (file_id, resolved_file_id, is_test) VALUES (300, 1, 1), (301, 1, 1);",
            )
            .unwrap();
        };

        let (conn, dir) = fan_in_fixture(&files, &[(1, 10)], CONFIG_FAN_IN_RULE);
        add_tests(&conn);
        let outcome = check_file_constraints(&conn, dir.path(), 1);
        assert!(outcome.active.is_empty(), "{:#?}", outcome.active);

        let rule = format!("{CONFIG_FAN_IN_RULE}include_tests = true\n");
        let (conn, dir) = fan_in_fixture(&files, &[(1, 10)], &rule);
        add_tests(&conn);
        let outcome = check_file_constraints(&conn, dir.path(), 1);
        assert_eq!(outcome.active.len(), 1);
        assert!(outcome.active[0].detail.contains("fan-in is 12"));
    }

    #[test]
    fn max_fan_in_glob_target() {
        let (conn, dir) = fan_in_fixture(
            &[(1, "src/core/config.rs"), (2, "src/core/utils.rs")],
            &[(1, 20), (2, 5)],
            r#"
[[constraint]]
kind = "max_fan_in"
target = "src/core/*"
threshold = 10
"#,
        );

        // File 1 matches glob and exceeds threshold
        let outcome = check_file_constraints(&conn, dir.path(), 1);
        assert_eq!(outcome.active.len(), 1);

        // File 2 matches glob but is below threshold
        let outcome = check_file_constraints(&conn, dir.path(), 2);
        assert!(outcome.active.is_empty());
    }

    /// A Rust crate on disk for the attribution tests: the base side of the
    /// edit is extracted from `src/editor.rs` as written here.
    fn write_editor_crate(dir: &Path, editor_on_disk: &str) {
        std::fs::write(
            dir.join("Cargo.toml"),
            "[package]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/editor.rs"), editor_on_disk).unwrap();
        std::fs::write(dir.join("src/config.rs"), "pub struct Settings;\n").unwrap();
    }

    /// Proposed outgoing edges of `src/editor.rs` (id 1), via the guard's own
    /// extractor.
    fn proposed_editor_edges(conn: &Connection, dir: &Path, content: &str) -> Vec<(i64, i64)> {
        let parsed = parse_proposed(&default_registry(), "src/editor.rs", content).unwrap();
        extract_proposed_imports(conn, dir, "src/editor.rs", 1, &parsed)
            .unwrap()
            .edges
    }

    #[test]
    fn max_fan_in_blocks_an_edit_that_adds_an_importer() {
        // Regression (sutra/456): the hub crossed the threshold since the last
        // full parse, so its stored fan_in_files (0) says nothing. The guard
        // must see live fan-in plus the importer this edit adds.
        let (conn, dir) = fan_in_fixture(
            &[(1, "src/editor.rs"), (2, "src/config.rs")],
            &[(2, 10)],
            CONFIG_FAN_IN_RULE,
        );
        write_editor_crate(dir.path(), "pub fn edit() {}\n");
        let proposed = proposed_editor_edges(
            &conn,
            dir.path(),
            "use crate::config::Settings;\npub fn edit() {}\n",
        );
        assert_eq!(proposed, vec![(1, 2)]);

        let outcome =
            check_proposed_file_constraints(&conn, dir.path(), "src/editor.rs", 1, &proposed, &[]);
        assert_eq!(outcome.active.len(), 1);
        let f = &outcome.active[0];
        assert!(f.detail.contains("fan-in is 11"), "{}", f.detail);
        assert_eq!(f.severity, Severity::Blocking);
        assert_eq!(f.delta, FindingDelta::Introduced);
    }

    #[test]
    fn max_fan_in_does_not_block_an_edit_that_keeps_an_existing_import() {
        // The editor already imports the over-threshold hub on disk; an edit
        // that keeps that import adds no importer and must not be denied.
        let (conn, dir) = fan_in_fixture(
            &[(1, "src/editor.rs"), (2, "src/config.rs")],
            &[(2, 15)],
            CONFIG_FAN_IN_RULE,
        );
        conn.execute(
            "INSERT INTO imports (file_id, resolved_file_id) VALUES (1, 2)",
            [],
        )
        .unwrap();
        write_editor_crate(
            dir.path(),
            "use crate::config::Settings;\npub fn edit() {}\n",
        );
        let proposed = proposed_editor_edges(
            &conn,
            dir.path(),
            "use crate::config::Settings;\npub fn edit() { let _ = 1; }\n",
        );

        let outcome =
            check_proposed_file_constraints(&conn, dir.path(), "src/editor.rs", 1, &proposed, &[]);
        assert_eq!(outcome.active.len(), 1);
        let f = &outcome.active[0];
        assert!(f.detail.contains("fan-in is 16"), "{}", f.detail);
        assert_eq!(f.severity, Severity::Informational);
        assert_eq!(f.delta, FindingDelta::PreExisting);
    }

    #[test]
    fn max_fan_in_edit_to_a_file_missing_on_disk_counts_as_added() {
        let (conn, dir) = fan_in_fixture(
            &[(1, "src/editor.rs"), (2, "src/config.rs")],
            &[(2, 15)],
            CONFIG_FAN_IN_RULE,
        );

        let outcome =
            check_proposed_file_constraints(&conn, dir.path(), "src/editor.rs", 1, &[(1, 2)], &[]);
        assert_eq!(outcome.active.len(), 1);
        assert_eq!(outcome.active[0].severity, Severity::Blocking);
        assert_eq!(outcome.active[0].delta, FindingDelta::Introduced);
    }

    #[test]
    fn root_manifest_rename_change_rechecks_members() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE imports (file_id INTEGER, imported_path TEXT, resolved_file_id INTEGER, is_test INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT, language TEXT);
             CREATE TABLE components (id TEXT, name TEXT, prior_paths TEXT, dissolved_at TEXT);
             CREATE TABLE constraint_waivers (id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, file_path TEXT, symbol_qualified_name TEXT, rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '');",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".sutra");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("rules.toml"),
            r#"
[[constraint]]
kind = "forbidden_external"
crates = ["arrow-core"]
name = "no-arrow"
"#,
        )
        .unwrap();

        // Current root manifest — no workspace renames
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"server\"]\n",
        )
        .unwrap();

        // Member manifest uses "innocent" with workspace = true
        let member_dir = dir.path().join("server");
        std::fs::create_dir_all(&member_dir).unwrap();
        std::fs::write(
            member_dir.join("Cargo.toml"),
            "[package]\nname = \"server\"\n\n[dependencies]\ninnocent = { workspace = true }\n",
        )
        .unwrap();

        // Proposed root edit introduces workspace rename: innocent → arrow-core
        let proposed_root = r#"
[workspace]
members = ["server"]

[workspace.dependencies]
innocent = { package = "arrow-core", version = "1" }
"#;
        let outcome = check_proposed_manifest(&conn, dir.path(), "Cargo.toml", proposed_root);
        assert!(
            !outcome.active.is_empty(),
            "should flag member's workspace=true alias resolving to constrained package"
        );
        assert!(
            outcome
                .active
                .iter()
                .any(|f| f.to_path == "crate:arrow-core")
        );
    }

    #[test]
    fn root_rename_ignores_preexisting_member_violations() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE imports (file_id INTEGER, imported_path TEXT, resolved_file_id INTEGER, is_test INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT, language TEXT);
             CREATE TABLE components (id TEXT, name TEXT, prior_paths TEXT, dissolved_at TEXT);
             CREATE TABLE constraint_waivers (id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, file_path TEXT, symbol_qualified_name TEXT, rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '');",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".sutra");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("rules.toml"),
            r#"
[[constraint]]
kind = "forbidden_external"
crates = ["arrow-core", "evil-crate"]
name = "no-bad-crates"
"#,
        )
        .unwrap();

        // Current root has no renames; member already has a direct forbidden dep
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"server\"]\n",
        )
        .unwrap();
        let member_dir = dir.path().join("server");
        std::fs::create_dir_all(&member_dir).unwrap();
        std::fs::write(
            member_dir.join("Cargo.toml"),
            "[package]\nname = \"server\"\n\n[dependencies]\nevil-crate = \"1\"\ninnocent = { workspace = true }\n",
        )
        .unwrap();

        // Proposed root adds a rename for "innocent" → arrow-core, but should
        // NOT surface the pre-existing evil-crate violation
        let proposed_root = r#"
[workspace]
members = ["server"]

[workspace.dependencies]
innocent = { package = "arrow-core", version = "1" }
"#;
        let outcome = check_proposed_manifest(&conn, dir.path(), "Cargo.toml", proposed_root);
        let member_findings: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.from_path == "server/Cargo.toml")
            .collect();
        assert!(
            member_findings
                .iter()
                .any(|f| f.to_path == "crate:arrow-core"),
            "should flag the newly introduced arrow-core via rename"
        );
        assert!(
            !member_findings
                .iter()
                .any(|f| f.to_path == "crate:evil-crate"),
            "should NOT surface pre-existing evil-crate violation"
        );
    }

    #[test]
    fn root_rename_skips_non_workspace_members() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE imports (file_id INTEGER, imported_path TEXT, resolved_file_id INTEGER, is_test INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT, language TEXT);
             CREATE TABLE components (id TEXT, name TEXT, prior_paths TEXT, dissolved_at TEXT);
             CREATE TABLE constraint_waivers (id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, file_path TEXT, symbol_qualified_name TEXT, rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT '');",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".sutra");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(
            rules_dir.join("rules.toml"),
            r#"
[[constraint]]
kind = "forbidden_external"
crates = ["arrow-core"]
name = "no-arrow"
"#,
        )
        .unwrap();

        // Root declares only "server" as member, but a vendored crate also exists
        std::fs::write(
            dir.path().join("Cargo.toml"),
            "[workspace]\nmembers = [\"server\"]\n",
        )
        .unwrap();
        let member_dir = dir.path().join("server");
        std::fs::create_dir_all(&member_dir).unwrap();
        std::fs::write(
            member_dir.join("Cargo.toml"),
            "[package]\nname = \"server\"\n\n[dependencies]\n",
        )
        .unwrap();

        // Vendored crate NOT in workspace.members, uses the alias
        let vendored_dir = dir.path().join("vendored");
        std::fs::create_dir_all(&vendored_dir).unwrap();
        std::fs::write(
            vendored_dir.join("Cargo.toml"),
            "[package]\nname = \"vendored\"\n\n[dependencies]\ninnocent = { workspace = true }\n",
        )
        .unwrap();

        let proposed_root = r#"
[workspace]
members = ["server"]

[workspace.dependencies]
innocent = { package = "arrow-core", version = "1" }
"#;
        let outcome = check_proposed_manifest(&conn, dir.path(), "Cargo.toml", proposed_root);
        let vendored_findings: Vec<_> = outcome
            .active
            .iter()
            .filter(|f| f.from_path == "vendored/Cargo.toml")
            .collect();
        assert!(
            vendored_findings.is_empty(),
            "should not check non-member vendored crate; got: {:?}",
            vendored_findings
                .iter()
                .map(|f| &f.to_path)
                .collect::<Vec<_>>()
        );
    }

    fn setup_signature_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT);
             CREATE TABLE symbols (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 file_id INTEGER NOT NULL,
                 qualified_name TEXT NOT NULL,
                 short_name TEXT NOT NULL,
                 kind TEXT NOT NULL,
                 signature TEXT,
                 signature_hash TEXT,
                 visibility TEXT,
                 start_line INTEGER NOT NULL DEFAULT 0,
                 start_col INTEGER NOT NULL DEFAULT 0,
                 end_line INTEGER NOT NULL DEFAULT 0,
                 end_col INTEGER NOT NULL DEFAULT 0,
                 parent_symbol_id INTEGER
             );
             INSERT INTO files VALUES (1, 'src/lib.rs');",
        )
        .unwrap();
        conn
    }

    fn insert_symbol(
        conn: &Connection,
        file_id: i64,
        name: &str,
        sig_hash: Option<&str>,
        vis: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO symbols (file_id, qualified_name, short_name, kind, signature_hash, visibility)
             VALUES (?1, ?2, ?2, 'function', ?3, ?4)",
            params![file_id, name, sig_hash, vis],
        )
        .unwrap();
    }

    #[test]
    fn signature_preserving_body_local_edit() {
        let conn = setup_signature_db();
        insert_symbol(&conn, 1, "do_thing", Some("abc123"), Some("pub"));
        let code = "pub fn do_thing(x: i32) -> bool {\n    x > 0\n}\n";
        let parsed = parse_proposed(&default_registry(), "src/lib.rs", code).unwrap();
        let proposed_flat = crate::parser::flatten_symbols(&parsed.symbols);
        assert_eq!(proposed_flat.len(), 1);
        let sym = proposed_flat[0];
        assert_eq!(sym.qualified_name, "do_thing");
        conn.execute(
            "UPDATE symbols SET signature_hash = ?1, visibility = ?2 WHERE qualified_name = 'do_thing'",
            params![sym.signature_hash, sym.visibility],
        ).unwrap();
        assert!(is_signature_preserving(&conn, 1, &parsed));
    }

    #[test]
    fn signature_change_not_preserving() {
        let conn = setup_signature_db();
        insert_symbol(&conn, 1, "do_thing", Some("old_hash"), Some("pub"));
        let code = "pub fn do_thing(x: i32, y: i32) -> bool {\n    x > y\n}\n";
        let parsed = parse_proposed(&default_registry(), "src/lib.rs", code).unwrap();
        assert!(!is_signature_preserving(&conn, 1, &parsed));
    }

    #[test]
    fn visibility_change_not_preserving() {
        let conn = setup_signature_db();
        let code = "pub(crate) fn do_thing(x: i32) -> bool {\n    x > 0\n}\n";
        let parsed = parse_proposed(&default_registry(), "src/lib.rs", code).unwrap();
        let sym = &crate::parser::flatten_symbols(&parsed.symbols)[0];
        // Same signature_hash but different visibility
        insert_symbol(
            &conn,
            1,
            "do_thing",
            sym.signature_hash.as_deref(),
            Some("pub"),
        );
        assert!(!is_signature_preserving(&conn, 1, &parsed));
    }

    #[test]
    fn symbol_deleted_not_preserving() {
        let conn = setup_signature_db();
        insert_symbol(&conn, 1, "do_thing", Some("abc"), Some("pub"));
        insert_symbol(&conn, 1, "helper", Some("def"), None);
        let code = "pub fn do_thing(x: i32) -> bool {\n    x > 0\n}\n";
        let parsed = parse_proposed(&default_registry(), "src/lib.rs", code).unwrap();
        let sym = &crate::parser::flatten_symbols(&parsed.symbols)[0];
        conn.execute(
            "UPDATE symbols SET signature_hash = ?1, visibility = ?2 WHERE qualified_name = 'do_thing'",
            params![sym.signature_hash, sym.visibility],
        ).unwrap();
        assert!(!is_signature_preserving(&conn, 1, &parsed));
    }

    #[test]
    fn new_symbol_added_is_preserving() {
        let conn = setup_signature_db();
        let code = "pub fn do_thing(x: i32) -> bool {\n    x > 0\n}\nfn helper() {}\n";
        let parsed = parse_proposed(&default_registry(), "src/lib.rs", code).unwrap();
        let sym = crate::parser::flatten_symbols(&parsed.symbols)
            .into_iter()
            .find(|s| s.qualified_name == "do_thing")
            .unwrap();
        insert_symbol(
            &conn,
            1,
            "do_thing",
            sym.signature_hash.as_deref(),
            sym.visibility.as_deref(),
        );
        assert!(is_signature_preserving(&conn, 1, &parsed));
    }

    #[test]
    fn no_indexed_symbols_is_preserving() {
        let conn = setup_signature_db();
        let code = "fn new_thing() {}\n";
        let parsed = parse_proposed(&default_registry(), "src/lib.rs", code).unwrap();
        assert!(is_signature_preserving(&conn, 1, &parsed));
    }

    #[test]
    fn duplicate_kind_deleted_not_preserving() {
        let conn = setup_signature_db();
        // Index a struct and an impl with the same qualified_name
        conn.execute(
            "INSERT INTO symbols (file_id, qualified_name, short_name, kind, signature_hash, visibility)
             VALUES (1, 'Foo', 'Foo', 'struct', NULL, 'pub')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO symbols (file_id, qualified_name, short_name, kind, signature_hash, visibility)
             VALUES (1, 'Foo', 'Foo', 'impl', NULL, NULL)",
            [],
        ).unwrap();
        // Proposed content only has the impl, struct deleted
        let code = "impl Foo {\n    fn bar() {}\n}\n";
        let parsed = parse_proposed(&default_registry(), "src/lib.rs", code).unwrap();
        assert!(!is_signature_preserving(&conn, 1, &parsed));
    }

    // -----------------------------------------------------------------------
    // Pattern guard tests
    // -----------------------------------------------------------------------

    fn setup_pattern_db(
        rules_toml: &str,
        files: &[(&str, &str)],
    ) -> (Connection, tempfile::TempDir) {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE constraint_waivers (\
                id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, \
                file_path TEXT, symbol_qualified_name TEXT, \
                rationale TEXT DEFAULT '', waived_by TEXT DEFAULT '', \
                created_at TEXT DEFAULT '', updated_at TEXT DEFAULT ''\
             );",
        )
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let rules_dir = dir.path().join(".sutra");
        std::fs::create_dir_all(&rules_dir).unwrap();
        std::fs::write(rules_dir.join("rules.toml"), rules_toml).unwrap();

        for (path, content) in files {
            let full = dir.path().join(path);
            if let Some(parent) = full.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(full, content).unwrap();
        }

        (conn, dir)
    }

    const CLONE_RULE: &str = r#"
[[constraint]]
kind = "forbidden_pattern"
language = "rust"
query = '(call_expression function: (field_expression field: (field_identifier) @m (#eq? @m "clone"))) @match'
name = "no-clone"
severity = "blocking"
scope = "src/"
provenance = "coding_discipline"
"#;

    const ADVISORY_CLONE_RULE: &str = r#"
[[constraint]]
kind = "forbidden_pattern"
language = "rust"
query = '(call_expression function: (field_expression field: (field_identifier) @m (#eq? @m "clone"))) @match'
name = "no-clone"
severity = "advisory"
scope = "src/"
"#;

    #[test]
    fn pattern_introduced_denied() {
        let disk_content = "fn main() {\n    let x = 1;\n}\n";
        let proposed_content = "fn main() {\n    let x = vec![1].clone();\n}\n";
        let (conn, dir) = setup_pattern_db(CLONE_RULE, &[("src/lib.rs", disk_content)]);

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert_eq!(outcome.active.len(), 1);
        assert_eq!(outcome.active[0].severity, Severity::Blocking);
        assert!(outcome.active[0].constraint_name.as_deref() == Some("no-clone"));
    }

    #[test]
    fn pattern_preexisting_allowed() {
        let disk_content = "fn main() {\n    let x = vec![1].clone();\n}\n";
        let proposed_content = "fn main() {\n    let x = vec![1].clone();\n    let y = 2;\n}\n";
        let (conn, dir) = setup_pattern_db(CLONE_RULE, &[("src/lib.rs", disk_content)]);

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert!(
            outcome.active.is_empty(),
            "pre-existing match should be grandfathered"
        );
    }

    /// A pure rename changes the enclosing symbol of every match inside the
    /// function; it must not read as introducing them (f9e19e6, sutra/472).
    #[test]
    fn pattern_rename_does_not_reintroduce() {
        let disk_content =
            "fn old_name(v: &Vec<u8>) -> Vec<u8> {\n    let a = v.clone();\n    a.clone()\n}\n";
        let proposed_content =
            "fn new_name(v: &Vec<u8>) -> Vec<u8> {\n    let a = v.clone();\n    a.clone()\n}\n";
        let (conn, dir) = setup_pattern_db(CLONE_RULE, &[("src/lib.rs", disk_content)]);

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert!(
            outcome.active.is_empty(),
            "rename re-introduced matches: {:?}",
            outcome.active
        );

        // A genuinely added match in the renamed function still counts.
        let grown = "fn new_name(v: &Vec<u8>) -> Vec<u8> {\n    let a = v.clone();\n    let b = a.clone();\n    a.clone()\n}\n";
        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", grown);
        assert_eq!(outcome.active.len(), 1, "{:?}", outcome.active);
        assert_eq!(
            outcome.active[0].enclosing_symbol.as_deref(),
            Some("new_name")
        );
    }

    /// Rename-robustness must not blind the guard to moves: a grandfathered
    /// match moved into another function that already existed is still new,
    /// because its source function still exists (sutra-python-repo-notes §4).
    #[test]
    fn pattern_move_between_existing_functions_still_introduced() {
        let disk_content = "fn a(v: &Vec<u8>) -> Vec<u8> {\n    v.clone()\n}\nfn b(v: &Vec<u8>) -> usize {\n    v.len()\n}\n";
        let proposed_content = "fn a(v: &Vec<u8>) -> usize {\n    v.len()\n}\nfn b(v: &Vec<u8>) -> Vec<u8> {\n    v.clone()\n}\n";
        let (conn, dir) = setup_pattern_db(CLONE_RULE, &[("src/lib.rs", disk_content)]);

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert_eq!(outcome.active.len(), 1, "{:?}", outcome.active);
        assert_eq!(outcome.active[0].enclosing_symbol.as_deref(), Some("b"));
    }

    /// Deleting the source function does not turn a move into an existing
    /// function into a rename: the destination must be a new symbol (sutra/489).
    #[test]
    fn pattern_move_into_existing_after_deleting_source_still_introduced() {
        let disk_content = "fn a(v: &Vec<u8>) -> Vec<u8> {\n    v.clone()\n}\nfn b(v: &Vec<u8>) -> usize {\n    v.len()\n}\n";
        let proposed_content = "fn b(v: &Vec<u8>) -> Vec<u8> {\n    v.clone()\n}\n";
        let (conn, dir) = setup_pattern_db(CLONE_RULE, &[("src/lib.rs", disk_content)]);

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert_eq!(outcome.active.len(), 1, "{:?}", outcome.active);
        assert_eq!(outcome.active[0].enclosing_symbol.as_deref(), Some("b"));
    }

    /// Justifying the grandfathered match and adding an identical unjustified
    /// one must not let the new match inherit the old one's budget — with or
    /// without a rename (sutra/489).
    #[test]
    fn pattern_justified_twin_does_not_shield_new_match() {
        let rule = format!("{CLONE_RULE}justify = \"clone:\"\n");
        let disk_content = "fn old_name(v: &Vec<u8>) -> Vec<u8> {\n    v.clone()\n}\n";
        let (conn, dir) = setup_pattern_db(&rule, &[("src/lib.rs", disk_content)]);

        for name in ["old_name", "new_name"] {
            let proposed_content = format!(
                "fn {name}(v: &Vec<u8>) -> Vec<u8> {{\n    // clone: fixture needs an owned copy\n    let a = v.clone();\n    let _b = v.clone();\n    a\n}}\n"
            );
            let outcome =
                check_proposed_patterns(&conn, dir.path(), "src/lib.rs", &proposed_content);
            assert_eq!(outcome.active.len(), 1, "{name}: {:?}", outcome.active);
            assert_eq!(outcome.active[0].enclosing_symbol.as_deref(), Some(name));
        }
    }

    /// Renaming one of two same-named symbols (two `impl S` blocks each with an
    /// `S::f`) is a rename, not an introduction (sutra/489).
    #[test]
    fn pattern_rename_one_of_duplicate_names_does_not_reintroduce() {
        let disk_content = "struct S;\nimpl S {\n    fn f(v: &Vec<u8>) -> Vec<u8> {\n        v.clone()\n    }\n}\nimpl S {\n    fn f(v: &Vec<u8>) -> Vec<u8> {\n        v.clone()\n    }\n}\n";
        let proposed_content = "struct S;\nimpl S {\n    fn f(v: &Vec<u8>) -> Vec<u8> {\n        v.clone()\n    }\n}\nimpl S {\n    fn g(v: &Vec<u8>) -> Vec<u8> {\n        v.clone()\n    }\n}\n";
        let (conn, dir) = setup_pattern_db(CLONE_RULE, &[("src/lib.rs", disk_content)]);

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert!(outcome.active.is_empty(), "{:?}", outcome.active);
    }

    /// The `justify` marker waives at the guard exactly as it does at check:
    /// both go through `check_forbidden_patterns` + `waivers::partition`.
    #[test]
    fn pattern_justified_match_waived_at_guard() {
        let rule = format!("{CLONE_RULE}justify = \"clone:\"\n");
        let disk_content = "fn main() {\n    let x = 1;\n}\n";
        let proposed_content = "fn main() {\n    // clone: fixture needs an owned copy\n    let x = vec![1].clone();\n}\n";
        let (conn, dir) = setup_pattern_db(&rule, &[("src/lib.rs", disk_content)]);

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert!(outcome.active.is_empty(), "{:?}", outcome.active);
        assert_eq!(outcome.waived.len(), 1);
        assert_eq!(outcome.waived[0].rationale, "fixture needs an owned copy");
        assert_eq!(outcome.waived[0].waived_by, crate::waivers::JUSTIFIED_BY);

        // A bare marker records no decision and justifies nothing.
        let bare = "fn main() {\n    // clone:\n    let x = vec![1].clone();\n}\n";
        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", bare);
        assert_eq!(outcome.active.len(), 1);
    }

    #[test]
    fn pattern_waiver_bypass_at_symbol_level() {
        let disk_content = "fn main() {\n    let x = 1;\n}\n";
        let proposed_content = "fn main() {\n    let x = vec![1].clone();\n}\n";
        let (conn, dir) = setup_pattern_db(CLONE_RULE, &[("src/lib.rs", disk_content)]);

        let mut loaded = crate::rules::load_rules(dir.path()).unwrap();
        let (constraints, _) = loaded.all_constraints();
        let rule_id = constraints
            .iter()
            .find(|c| c.name.as_deref() == Some("no-clone"))
            .unwrap()
            .id
            .to_string();

        conn.execute(
            "INSERT INTO constraint_waivers \
             (constraint_id, constraint_name, file_path, symbol_qualified_name, rationale, waived_by) \
             VALUES (?1, 'no-clone', 'src/lib.rs', 'main', 'API requires owned', 'test')",
            params![rule_id],
        )
        .unwrap();
        // The cached row is only authoritative while the cache is fresh, i.e.
        // projected from the accepted.toml currently on disk against these rules.
        let hash = crate::constraints::accepted::current_marker(dir.path(), &constraints).unwrap();
        conn.execute_batch("CREATE TABLE accepted_sync (id INTEGER PRIMARY KEY, file_hash TEXT);")
            .unwrap();
        conn.execute(
            "INSERT INTO accepted_sync (id, file_hash) VALUES (1, ?1)",
            params![hash],
        )
        .unwrap();

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert!(
            outcome.active.is_empty(),
            "waived symbol should be excluded from both counts"
        );
        assert_eq!(outcome.waived.len(), 1);
    }

    /// A waiver hand-added to accepted.toml that no server pass has projected
    /// yet (stale cache) is honoured at edit time, exactly as the next review
    /// will honour it (sutra/459).
    #[test]
    fn pattern_waiver_from_accepted_toml_with_stale_cache() {
        let disk_content = "fn main() {\n    let x = 1;\n}\n";
        let proposed_content = "fn main() {\n    let x = vec![1].clone();\n}\n";
        let (conn, dir) = setup_pattern_db(CLONE_RULE, &[("src/lib.rs", disk_content)]);

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert_eq!(outcome.active.len(), 1, "denied before the waiver exists");

        std::fs::write(
            dir.path().join(".sutra/accepted.toml"),
            "[[waiver]]\nconstraint = \"no-clone\"\nfile = \"src/lib.rs\"\n\
             symbol = \"main\"\nrationale = \"API requires owned\"\nby = \"test\"\n",
        )
        .unwrap();

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert!(
            outcome.active.is_empty(),
            "file-only waiver must be honoured"
        );
        assert_eq!(outcome.waived.len(), 1);
    }

    /// Instance acks are a report-only surface (sutra/305). The edit-time guard
    /// must never read them: a newly introduced clone stays denied even when an
    /// ack row would suppress that exact content key on the `violations` report.
    #[test]
    fn pattern_ack_does_not_relax_guard() {
        let disk_content = "fn main() {\n    let x = vec![1].clone();\n}\n";
        let proposed_content =
            "fn main() {\n    let x = vec![1].clone();\n    let y = vec![2].clone();\n}\n";
        let (conn, dir) = setup_pattern_db(CLONE_RULE, &[("src/lib.rs", disk_content)]);

        let rule_id = {
            let mut loaded = crate::rules::load_rules(dir.path()).unwrap();
            let (constraints, _) = loaded.all_constraints();
            constraints
                .iter()
                .find(|c| c.name.as_deref() == Some("no-clone"))
                .unwrap()
                .id
                .to_string()
        };

        // An ack that WOULD zero this key out on the report surface.
        conn.execute_batch(
            "CREATE TABLE constraint_instance_acks (\
                id INTEGER PRIMARY KEY, constraint_id TEXT, constraint_name TEXT, \
                file_path TEXT, enclosing_symbol TEXT, snippet TEXT, \
                accepted_count INTEGER DEFAULT 1, rationale TEXT, \
                acked_by TEXT DEFAULT '', created_at TEXT DEFAULT '', updated_at TEXT DEFAULT ''\
             );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO constraint_instance_acks \
             (constraint_id, file_path, enclosing_symbol, snippet, accepted_count, acked_by) \
             VALUES (?1, 'src/lib.rs', 'main', 'vec![2].clone()', 99, 'test')",
            params![rule_id],
        )
        .unwrap();

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert_eq!(
            outcome.active.len(),
            1,
            "the guard must ignore instance acks; the introduced clone stays denied"
        );
    }

    #[test]
    fn pattern_advisory_not_evaluated() {
        let disk_content = "fn main() {\n    let x = 1;\n}\n";
        let proposed_content = "fn main() {\n    let x = vec![1].clone();\n}\n";
        let (conn, dir) = setup_pattern_db(ADVISORY_CLONE_RULE, &[("src/lib.rs", disk_content)]);

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert!(
            outcome.active.is_empty(),
            "advisory pattern rules are review-only; the guard must not evaluate them"
        );
    }

    #[test]
    fn pattern_write_tool_new_file() {
        let proposed_content = "fn process() {\n    let data = input.clone();\n}\n";
        let (conn, dir) = setup_pattern_db(CLONE_RULE, &[]);

        let outcome =
            check_proposed_patterns(&conn, dir.path(), "src/new_file.rs", proposed_content);
        assert_eq!(
            outcome.active.len(),
            1,
            "Write to new file: all matches are introduced"
        );
    }

    #[test]
    fn pattern_introduced_only_reports_delta() {
        let disk_content = "fn main() {\n\
            \x20   let a = vec![1].clone();\n\
            \x20   let b = vec![2].clone();\n\
            }\n";
        let proposed_content = "fn main() {\n\
            \x20   let a = vec![1].clone();\n\
            \x20   let b = vec![2].clone();\n\
            \x20   let c = vec![3].clone();\n\
            }\n";
        let (conn, dir) = setup_pattern_db(CLONE_RULE, &[("src/lib.rs", disk_content)]);

        let outcome = check_proposed_patterns(&conn, dir.path(), "src/lib.rs", proposed_content);
        assert_eq!(
            outcome.active.len(),
            1,
            "only the 1 introduced match should be active, not all 3"
        );
    }

    // -----------------------------------------------------------------------
    // Ratchet guard: rules.toml weakening detection
    // -----------------------------------------------------------------------

    fn setup_ratchet_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE constraint_ratchets (
                id                   INTEGER PRIMARY KEY AUTOINCREMENT,
                constraint_id        TEXT NOT NULL UNIQUE,
                name                 TEXT,
                rendered_description TEXT NOT NULL,
                severity_floor       TEXT NOT NULL,
                registered_at        TEXT NOT NULL DEFAULT (datetime('now')),
                released_at          TEXT,
                released_by          TEXT,
                release_rationale    TEXT
            );",
        )
        .unwrap();
        conn
    }

    fn insert_ratchet(
        conn: &Connection,
        constraint_id: &str,
        name: Option<&str>,
        desc: &str,
        severity: &str,
    ) {
        conn.execute(
            "INSERT INTO constraint_ratchets (constraint_id, name, rendered_description, severity_floor) \
             VALUES (?1, ?2, ?3, ?4)",
            params![constraint_id, name, desc, severity],
        )
        .unwrap();
    }

    fn release_ratchet(conn: &Connection, constraint_id: &str) {
        conn.execute(
            "UPDATE constraint_ratchets SET released_at = datetime('now'), \
             released_by = 'test', release_rationale = 'test release' \
             WHERE constraint_id = ?1",
            params![constraint_id],
        )
        .unwrap();
    }

    const RATCHETED_RULES: &str = "\
[ratchet]
all = true

[[constraint]]
kind = \"forbidden_dep\"
from = \"domain\"
to = \"infrastructure\"
severity = \"blocking\"
name = \"no-domain-to-infra\"
";

    #[test]
    fn ratchet_deletion_denied() {
        let conn = setup_ratchet_db();
        // Parse the rules to get the real constraint ID
        let mut rules = crate::rules::parse_rules(RATCHETED_RULES).unwrap();
        let (constraints, _) = rules.all_constraints();
        let cid = constraints[0].id.as_ref();

        insert_ratchet(
            &conn,
            cid,
            Some("no-domain-to-infra"),
            "forbidden_dep: domain \u{2192} infrastructure",
            "blocking",
        );

        // Proposed TOML with the constraint removed
        let proposed = "[ratchet]\nall = true\n";
        let violations = check_proposed_rules_ratchet(&conn, proposed);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].constraint_id, cid);
        assert!(matches!(violations[0].kind, RatchetViolationKind::Deleted));
    }

    #[test]
    fn ratchet_severity_lowering_denied() {
        let conn = setup_ratchet_db();
        let mut rules = crate::rules::parse_rules(RATCHETED_RULES).unwrap();
        let (constraints, _) = rules.all_constraints();
        let cid = constraints[0].id.as_ref();

        insert_ratchet(
            &conn,
            cid,
            Some("no-domain-to-infra"),
            "forbidden_dep: domain \u{2192} infrastructure",
            "blocking",
        );

        // Same constraint but severity lowered to advisory
        let proposed = "\
[ratchet]
all = true

[[constraint]]
kind = \"forbidden_dep\"
from = \"domain\"
to = \"infrastructure\"
severity = \"advisory\"
name = \"no-domain-to-infra\"
";
        let violations = check_proposed_rules_ratchet(&conn, proposed);
        assert_eq!(violations.len(), 1);
        assert!(matches!(
            violations[0].kind,
            RatchetViolationKind::SeverityLowered { .. }
        ));
    }

    #[test]
    fn ratchet_addition_passes() {
        let conn = setup_ratchet_db();
        // No ratchets in DB — adding new constraints is always fine
        let violations = check_proposed_rules_ratchet(&conn, RATCHETED_RULES);
        assert!(violations.is_empty());
    }

    #[test]
    fn ratchet_severity_increase_passes() {
        let conn = setup_ratchet_db();
        let mut rules = crate::rules::parse_rules(RATCHETED_RULES).unwrap();
        let (constraints, _) = rules.all_constraints();
        let cid = constraints[0].id.as_ref();

        // Floor is advisory, proposed is blocking — that's an increase, should pass
        insert_ratchet(
            &conn,
            cid,
            Some("no-domain-to-infra"),
            "forbidden_dep: domain \u{2192} infrastructure",
            "advisory",
        );

        let violations = check_proposed_rules_ratchet(&conn, RATCHETED_RULES);
        assert!(violations.is_empty());
    }

    #[test]
    fn ratchet_released_constraint_deletable() {
        let conn = setup_ratchet_db();
        let mut rules = crate::rules::parse_rules(RATCHETED_RULES).unwrap();
        let (constraints, _) = rules.all_constraints();
        let cid = constraints[0].id.as_ref();

        insert_ratchet(
            &conn,
            cid,
            Some("no-domain-to-infra"),
            "forbidden_dep: domain \u{2192} infrastructure",
            "blocking",
        );
        release_ratchet(&conn, cid);

        // After release, deletion is fine
        let proposed = "[ratchet]\nall = true\n";
        let violations = check_proposed_rules_ratchet(&conn, proposed);
        assert!(violations.is_empty());
    }

    #[test]
    fn ratchet_non_ratcheted_constraint_freely_editable() {
        let conn = setup_ratchet_db();
        // DB has ratchet for one constraint, but we're editing a different one
        insert_ratchet(
            &conn,
            "deadbeef",
            Some("other-rule"),
            "some other rule",
            "blocking",
        );

        // Proposed TOML doesn't include "deadbeef" but that constraint is ratcheted
        // — this SHOULD deny because deadbeef is missing. But if we want to test
        // that non-ratcheted constraints can be freely edited, we need a proposed
        // TOML that keeps the ratcheted one and changes something else.
        let proposed = "\
[[constraint]]
kind = \"forbidden_dep\"
from = \"domain\"
to = \"infrastructure\"
severity = \"advisory\"
name = \"some-new-rule\"
";
        // deadbeef is missing from proposed -> violation
        let violations = check_proposed_rules_ratchet(&conn, proposed);
        assert_eq!(violations.len(), 1);
        assert_eq!(violations[0].constraint_id, "deadbeef");
    }

    #[test]
    fn ratchet_malformed_toml_passes_through() {
        let conn = setup_ratchet_db();
        insert_ratchet(&conn, "abc123", Some("rule"), "desc", "blocking");

        let violations = check_proposed_rules_ratchet(&conn, "this is {{ not valid toml");
        assert!(violations.is_empty(), "malformed TOML should pass through");
    }

    #[test]
    fn ratchet_deny_message_teaches_ceremony() {
        let violations = vec![RatchetViolation {
            constraint_id: "abc12345".to_string(),
            name: Some("no-domain-to-infra".to_string()),
            rendered_description: "forbidden_dep: domain \u{2192} infrastructure".to_string(),
            kind: RatchetViolationKind::Deleted,
        }];
        let msg = format_ratchet_deny(&violations);
        assert!(msg.contains("sutra ratchet release"));
        assert!(msg.contains("no-domain-to-infra"));
        assert!(msg.contains("deleted"));
    }

    // -----------------------------------------------------------------------
    // Ratchet guard: rules.toml advisory parse-error surfacing (sutra/301)
    // -----------------------------------------------------------------------

    #[test]
    fn parse_errors_surface_removed_conventions_block() {
        let proposed = "\
[conventions]
suppress = [\"foo\"]
";
        let errors = proposed_rules_parse_errors(proposed);
        assert_eq!(errors.len(), 1, "the [conventions] block should warn");
        assert!(
            errors[0].contains("conventions") && errors[0].contains("removed"),
            "warning should name the removed block: {}",
            errors[0]
        );
    }

    #[test]
    fn parse_errors_surface_unknown_constraint_kind() {
        let proposed = "\
[[constraint]]
kind = \"totally_bogus_kind\"
severity = \"blocking\"
";
        let errors = proposed_rules_parse_errors(proposed);
        assert_eq!(errors.len(), 1, "an unknown kind should warn: {errors:?}");
    }

    #[test]
    fn parse_errors_empty_for_valid_rules() {
        let errors = proposed_rules_parse_errors(RATCHETED_RULES);
        assert!(errors.is_empty(), "valid rules should not warn: {errors:?}");
    }

    #[test]
    fn parse_errors_empty_for_malformed_toml() {
        // Mirrors the ratchet check: unparseable content bails silently rather
        // than blocking an edit-in-progress.
        let errors = proposed_rules_parse_errors("this is {{ not valid toml");
        assert!(errors.is_empty(), "malformed TOML should not warn");
    }
}
