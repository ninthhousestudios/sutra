use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Result, SutraError};

#[derive(Debug, Deserialize, Serialize)]
pub struct WorkspacesConfig {
    #[serde(default)]
    pub workspace: Vec<WorkspaceEntry>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct WorkspaceEntry {
    pub id: String,
    pub root: PathBuf,
    pub languages: Vec<String>,
    /// When true, the index is treated as immutable: startup auto-reparse is
    /// skipped and freshness never reports the workspace as stale. Intended for
    /// frozen corpora (e.g. decompiled binaries) whose 20-minute reparse would
    /// otherwise be triggered by unrelated git HEAD moves. Reparse on explicit
    /// `sutra_workspace(action="reparse")` still runs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub frozen: bool,
}

/// Load workspace config from `path`. Returns an empty config if the file does
/// not exist yet.
pub fn load_workspaces(path: &Path) -> Result<WorkspacesConfig> {
    if !path.exists() {
        return Ok(WorkspacesConfig {
            workspace: Vec::new(),
        });
    }
    let raw = fs::read_to_string(path)?;
    let mut config: WorkspacesConfig = toml::from_str(&raw).map_err(|e| {
        SutraError::Parse(format!(
            "failed to parse workspaces config at {}: {e}",
            path.display()
        ))
    })?;
    for entry in &mut config.workspace {
        entry.languages = canonical_languages(&entry.languages);
    }
    Ok(config)
}

/// Declared workspace languages with aliases (`c++`, `cxx`) mapped onto the
/// registered adapter id, deduplicated in declaration order. Without this an
/// alias matches no adapter and the workspace silently indexes nothing for it.
pub fn canonical_languages(langs: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(langs.len());
    for lang in langs {
        let id = crate::parser::adapter::canonical_language_id(lang);
        if !out.iter().any(|l| l.eq_ignore_ascii_case(&id)) {
            out.push(id);
        }
    }
    out
}

/// Reject DB directories that would place a workspace's index inside that
/// workspace root. This catches misconfigurations like:
/// `SUTRA_DB_DIR=/home/user/projects` with workspace id `app` and root
/// `/home/user/projects/app`, which would create `/home/user/projects/app/index.db`.
pub fn validate_db_dir_outside_workspaces(db_dir: &Path, config: &WorkspacesConfig) -> Result<()> {
    for entry in &config.workspace {
        validate_db_dir_for_workspace(db_dir, entry)?;
    }
    Ok(())
}

pub fn validate_db_dir_for_workspace(db_dir: &Path, entry: &WorkspaceEntry) -> Result<()> {
    let root = normalize_path(&entry.root);
    let db_workspace_dir = normalize_path(&db_dir.join(&entry.id));

    if db_workspace_dir == root || db_workspace_dir.starts_with(&root) {
        return Err(SutraError::InvalidArgument {
            tool: "startup",
            argument: "SUTRA_DB_DIR",
            constraint: format!(
                "database directory '{}' would place workspace '{}' index inside its root '{}'",
                db_dir.display(),
                entry.id,
                entry.root.display(),
            ),
            received: Some(db_dir.display().to_string()),
            next_action: "Set SUTRA_DB_DIR=/home/josh/.sutra and SUTRA_WORKSPACES=/home/josh/.sutra/workspaces.toml, then restart Sutra.".to_string(),
        });
    }

    Ok(())
}

/// Serialize `config` to TOML and write it to `path`, creating parent
/// directories as needed. The write is atomic: we write to a temp file in the
/// same directory and then rename.
pub fn save_workspaces(path: &Path, config: &WorkspacesConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let serialized = toml::to_string_pretty(config)
        .map_err(|e| SutraError::Internal(format!("failed to serialize workspaces config: {e}")))?;

    // Atomic write: temp file → rename
    let tmp_path = path.with_extension("toml.tmp");
    fs::write(&tmp_path, serialized.as_bytes())?;
    fs::rename(&tmp_path, path)?;

    Ok(())
}

/// Find a workspace entry by id in an already-loaded config.
/// Falls back to matching by root path or root basename if the exact id
/// doesn't match, so callers can pass `/home/user/project` instead of `project`.
pub fn resolve_workspace<'a>(config: &'a WorkspacesConfig, id: &str) -> Result<&'a WorkspaceEntry> {
    let id_trimmed = id.trim_end_matches('/');
    config
        .workspace
        .iter()
        .find(|w| w.id == id_trimmed)
        .or_else(|| {
            let path = std::path::Path::new(id_trimmed);
            config
                .workspace
                .iter()
                .find(|w| w.root == path)
                .or_else(|| {
                    let basename = path.file_name()?.to_str()?;
                    config.workspace.iter().find(|w| w.id == basename)
                })
        })
        .ok_or_else(|| SutraError::NotFound {
            tool: "workspaces",
            kind: format!("workspace '{id}'"),
            next_action: "List workspaces with 'sutra workspaces list'".to_string(),
        })
}

/// Find a registered workspace whose root is the same directory as `root`,
/// compared after normalization so symlinks, `.`, and `..` don't cause a miss.
///
/// Unlike [`resolve_workspace`] this never falls back to basename matching — it
/// answers only "is this exact directory already a workspace?", which is what a
/// path-based (re)registration needs so it can reuse a workspace registered
/// under a custom id rather than trying to add a self-overlapping duplicate.
pub fn find_by_root<'a>(config: &'a WorkspacesConfig, root: &Path) -> Option<&'a WorkspaceEntry> {
    let target = normalize_path(root);
    config
        .workspace
        .iter()
        .find(|w| normalize_path(&w.root) == target)
}

/// Add a new workspace entry to the config file. Returns an error if an entry
/// with the same id already exists, or if the new root overlaps an existing
/// workspace's root in either direction (ancestor or descendant). Overlap is
/// banned to prevent concurrent reparses against the same files.
pub fn add_workspace(path: &Path, entry: WorkspaceEntry) -> Result<()> {
    let mut config = load_workspaces(path)?;
    let id = &entry.id;
    if config.workspace.iter().any(|w| &w.id == id) {
        return Err(SutraError::InvalidArgument {
            tool: "workspaces",
            argument: "id",
            constraint: format!("workspace id must be unique, '{id}' already exists"),
            received: Some(id.to_string()),
            next_action: "Choose a different workspace id.".to_string(),
        });
    }
    if let Some(existing) = config
        .workspace
        .iter()
        .find(|w| roots_overlap(&w.root, &entry.root))
    {
        return Err(SutraError::InvalidArgument {
            tool: "workspaces",
            argument: "root",
            constraint: format!(
                "workspace root '{}' overlaps existing workspace '{}' (root '{}'); \
                 overlapping roots cause concurrent reparses to race",
                entry.root.display(),
                existing.id,
                existing.root.display(),
            ),
            received: Some(entry.root.display().to_string()),
            next_action: "Pick a non-overlapping root, or remove the conflicting workspace first."
                .to_string(),
        });
    }
    config.workspace.push(entry);
    save_workspaces(path, &config)
}

fn roots_overlap(a: &Path, b: &Path) -> bool {
    let a = normalize_path(a);
    let b = normalize_path(b);
    a == b || a.starts_with(&b) || b.starts_with(&a)
}

fn normalize_path(path: &Path) -> PathBuf {
    let absolute = path.canonicalize().unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .map(|cwd| cwd.join(path))
                .unwrap_or_else(|_| path.to_path_buf())
        }
    });

    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// Remove the workspace with the given id. Returns an error if it is not
/// found.
pub fn remove_workspace(path: &Path, id: &str) -> Result<()> {
    let mut config = load_workspaces(path)?;
    let before = config.workspace.len();
    config.workspace.retain(|w| w.id != id);
    if config.workspace.len() == before {
        return Err(SutraError::NotFound {
            tool: "workspaces",
            kind: format!("workspace '{id}'"),
            next_action: "List workspaces with 'sutra workspaces list'".to_string(),
        });
    }
    save_workspaces(path, &config)
}

/// Load and return all workspace entries.
pub fn list_workspaces(path: &Path) -> Result<Vec<WorkspaceEntry>> {
    Ok(load_workspaces(path)?.workspace)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, root: &str) -> WorkspaceEntry {
        WorkspaceEntry {
            id: id.into(),
            root: PathBuf::from(root),
            languages: vec!["python".into()],
            frozen: false,
        }
    }

    // sutra/535: `c++`/`cxx` are accepted spellings of the `cpp` adapter id
    // (sutra/525). Stored verbatim they match no adapter, so the walk filter
    // would yield no C++ extensions and the workspace would index nothing.
    #[test]
    fn cpp_aliases_canonicalize_to_the_adapter_id() {
        let declared: Vec<String> = ["C++", "cxx", "cpp", "c"].map(String::from).into();
        let langs = canonical_languages(&declared);
        assert_eq!(langs, vec!["cpp".to_string(), "c".to_string()]);

        let registry = crate::parser::adapter::LanguageRegistry::for_languages(&langs);
        let exts = registry.extensions_for_languages(&langs);
        for ext in ["cc", "cpp", "hpp", "h"] {
            assert!(exts.contains(&ext), "{ext} indexed for {langs:?}: {exts:?}");
        }

        let dir = tempfile::tempdir().expect("invariant: tempdir");
        let path = dir.path().join("workspaces.toml");
        std::fs::write(
            &path,
            "[[workspace]]\nid = \"leveldb\"\nroot = \"/nonexistent-sutra535/leveldb\"\nlanguages = [\"c++\"]\n",
        )
        .expect("invariant: config writes");
        let loaded = load_workspaces(&path).expect("invariant: config loads");
        assert_eq!(loaded.workspace[0].languages, vec!["cpp".to_string()]);
    }

    // sutra/355: a workspace whose id differs from its directory basename must
    // still be resolvable by its root, so a path-based (re)registration reuses
    // it instead of adding a self-overlapping duplicate.
    #[test]
    fn find_by_root_matches_custom_id_workspace() {
        let config = WorkspacesConfig {
            workspace: vec![entry("varuna", "/nonexistent-sutra355/proj/varuna360-core")],
        };
        let found = find_by_root(
            &config,
            Path::new("/nonexistent-sutra355/proj/varuna360-core"),
        );
        assert_eq!(found.map(|w| w.id.as_str()), Some("varuna"));

        // Basename-based resolution can't reach it — the gap find_by_root closes.
        assert!(resolve_workspace(&config, "varuna360-core").is_err());
    }

    #[test]
    fn find_by_root_normalizes_dot_and_parent_components() {
        let config = WorkspacesConfig {
            workspace: vec![entry("app", "/nonexistent-sutra355/proj/app")],
        };
        assert!(find_by_root(&config, Path::new("/nonexistent-sutra355/proj/./app")).is_some());
        assert!(
            find_by_root(&config, Path::new("/nonexistent-sutra355/proj/sub/../app")).is_some()
        );
    }

    #[test]
    fn find_by_root_rejects_subdir_and_sibling() {
        let config = WorkspacesConfig {
            workspace: vec![entry("app", "/nonexistent-sutra355/proj/app")],
        };
        assert!(find_by_root(&config, Path::new("/nonexistent-sutra355/proj/app/sub")).is_none());
        assert!(find_by_root(&config, Path::new("/nonexistent-sutra355/proj/other")).is_none());
    }
}
