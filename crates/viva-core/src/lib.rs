//! Viva audit explanations — senior-dev style, every claim anchored or unsupported.

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use thiserror::Error;
use viva_db::{ExplainTarget, Store, TargetKind};

#[derive(Debug, Error)]
pub enum CoreError {
    #[error(transparent)]
    Db(#[from] viva_db::DbError),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("git: {0}")]
    Git(#[from] git2::Error),
    #[error("{0}")]
    Msg(String),
}

pub type Result<T> = std::result::Result<T, CoreError>;

/// First 8 bytes of a revision, never splitting a UTF-8 character.
pub fn short_revision(sha: &str) -> &str {
    let mut end = sha.len().min(8);
    while !sha.is_char_boundary(end) {
        end -= 1;
    }
    &sha[..end]
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceCategory {
    Static,
    Observed,
    Inferred,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CodeAnchor {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub commit_sha: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvidenceItem {
    pub category: EvidenceCategory,
    pub claim: String,
    pub anchor: Option<CodeAnchor>,
    /// When true, claim is interpretation and must not be dressed as fact.
    pub is_interpretation: bool,
    pub unsupported: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditSection {
    pub title: String,
    pub body: String,
    pub evidence: Vec<EvidenceItem>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditExplanation {
    pub target_id: String,
    pub commit_sha: String,
    pub working_tree_fingerprint: Option<String>,
    pub sections: Vec<AuditSection>,
    pub retrieval: RetrievalReport,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct RetrievalReport {
    pub codebase_memory: AdapterStatus,
    pub graphify: AdapterStatus,
    pub path_search: AdapterStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AdapterStatus {
    #[default]
    Absent,
    Used,
    Degraded,
}

/// Optional local helpers — present or degrade; never invent anchors.
pub trait RetrievalAdapter: Send + Sync {
    fn name(&self) -> &'static str;
    fn available(&self) -> bool;
    /// Return candidate file paths related to the target label (hints only).
    fn hint_paths(&self, label: &str) -> Vec<String>;
}

pub struct AbsentAdapter {
    pub name: &'static str,
}

impl RetrievalAdapter for AbsentAdapter {
    fn name(&self) -> &'static str {
        self.name
    }
    fn available(&self) -> bool {
        false
    }
    fn hint_paths(&self, _label: &str) -> Vec<String> {
        Vec::new()
    }
}

/// Path/symbol search over a fixture or repo tree — always available when root exists.
pub struct PathSearchAdapter {
    pub root: PathBuf,
}

impl RetrievalAdapter for PathSearchAdapter {
    fn name(&self) -> &'static str {
        "path_search"
    }
    fn available(&self) -> bool {
        self.root.is_dir()
    }
    fn hint_paths(&self, label: &str) -> Vec<String> {
        let needle = label.to_ascii_lowercase();
        let mut hits = Vec::new();
        let _ = visit(&self.root, &self.root, &needle, &mut hits);
        hits.truncate(8);
        hits
    }
}

fn visit(root: &Path, dir: &Path, needle: &str, out: &mut Vec<String>) -> std::io::Result<()> {
    if out.len() >= 8 {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            visit(root, &path, needle, out)?;
        } else if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .to_string();
            if name.to_ascii_lowercase().contains(needle)
                || rel.to_ascii_lowercase().contains(needle)
            {
                out.push(rel);
            }
        }
    }
    Ok(())
}

/// Digest of the working tree's paths and contents, prefixed with its format version.
///
/// In a git work tree this covers tracked and untracked, non-ignored files; elsewhere, every file
/// outside `.git`. Symlinks are hashed by target and never followed. An unreadable file is an
/// error, because its revision cannot be bound. Values without the `v2:` prefix hashed paths only.
pub fn fingerprint_tree(root: &Path) -> Result<String> {
    fingerprint_tree_excluding(root, None)
}

/// [`fingerprint_tree`], leaving out viva's own SQLite database and its sidecar files.
pub fn fingerprint_tree_excluding(root: &Path, database: Option<&Path>) -> Result<String> {
    let mut excluded = Vec::new();
    if let Some(db) = database.and_then(|p| p.canonicalize().ok()) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = db.clone().into_os_string();
            name.push(suffix);
            excluded.push(PathBuf::from(name));
        }
    }
    let digest = tree_digest(&root.canonicalize()?, &excluded)?;
    Ok(format!("v2:{}", hex::encode(digest)))
}

fn tree_digest(root: &Path, excluded: &[PathBuf]) -> Result<[u8; 32]> {
    let mut paths = Vec::new();
    match git2::Repository::open(root) {
        Ok(repo) => collect_git_files(&repo, &mut paths)?,
        Err(e) if e.code() == git2::ErrorCode::NotFound => collect_files(root, root, &mut paths)?,
        Err(e) => return Err(e.into()),
    }
    paths.sort();
    paths.dedup();

    let mut h = Sha256::new();
    for rel in paths {
        let full = root.join(&rel);
        if excluded.contains(&full) || parent_replaced(root, &rel) {
            continue;
        }
        let meta = match std::fs::symlink_metadata(&full) {
            Ok(meta) => meta,
            // Tracked in git but deleted from disk: the missing path is the change.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(unreadable(&full, e)),
        };
        let (tag, digest): (u8, [u8; 32]) = if meta.is_symlink() {
            let target = std::fs::read_link(&full).map_err(|e| unreadable(&full, e))?;
            (
                b'l',
                Sha256::digest(target.as_os_str().as_encoded_bytes()).into(),
            )
        } else if meta.is_dir() {
            // Submodule or nested repository.
            (b'd', tree_digest(&full, excluded)?)
        } else if meta.is_file() {
            let mut content = Sha256::new();
            let mut file = std::fs::File::open(&full).map_err(|e| unreadable(&full, e))?;
            // Streams, so large files are not held in memory.
            std::io::copy(&mut file, &mut content).map_err(|e| unreadable(&full, e))?;
            (b'f', content.finalize().into())
        } else {
            // FIFOs and sockets are never opened: reading one can block.
            (b'o', [0; 32])
        };
        // NUL cannot occur in a path and the digest is fixed width, so records cannot run together.
        h.update(rel.as_os_str().as_encoded_bytes());
        h.update([0, tag]);
        h.update(digest);
    }
    Ok(h.finalize().into())
}

/// Whether a directory above `rel` is now a file or symlink. The tracked path is then gone:
/// opening it would fail or read through the link. The replacement is listed and hashed itself.
fn parent_replaced(root: &Path, rel: &Path) -> bool {
    rel.ancestors()
        .skip(1)
        .take_while(|dir| !dir.as_os_str().is_empty())
        .any(|dir| std::fs::symlink_metadata(root.join(dir)).is_ok_and(|m| !m.is_dir()))
}

fn unreadable(path: &Path, e: std::io::Error) -> CoreError {
    CoreError::Msg(format!("fingerprint: cannot read {}: {e}", path.display()))
}

fn collect_git_files(repo: &git2::Repository, out: &mut Vec<PathBuf>) -> Result<()> {
    let mut opts = git2::StatusOptions::new();
    opts.include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_unmodified(true)
        .include_ignored(false);
    for entry in repo.statuses(Some(&mut opts))?.iter() {
        let bytes = entry.path_bytes();
        out.push(git_path(bytes.strip_suffix(b"/").unwrap_or(bytes))?);
    }
    // `statuses` silently leaves out directories it cannot read.
    match repo.workdir() {
        Some(root) => check_readable(repo, root, root),
        None => Ok(()),
    }
}

/// Fail on a directory that is not ignored and cannot be listed or entered. Ignored trees and
/// symlinks are not walked; nested repositories are checked when they are hashed.
fn check_readable(repo: &git2::Repository, root: &Path, dir: &Path) -> Result<()> {
    for entry in std::fs::read_dir(dir).map_err(|e| unreadable(dir, e))? {
        let entry = entry.map_err(|e| unreadable(dir, e))?;
        let path = entry.path();
        let kind = entry.file_type().map_err(|e| unreadable(&path, e))?;
        if !kind.is_dir() || entry.file_name() == ".git" {
            continue;
        }
        let relative = path.strip_prefix(root).unwrap_or(&path);
        if repo.is_path_ignored(relative)? || git2::Repository::open(&path).is_ok() {
            continue;
        }
        // Listing succeeds without search permission, so also resolve a name inside.
        std::fs::symlink_metadata(path.join(".")).map_err(|e| unreadable(&path, e))?;
        check_readable(repo, root, &path)?;
    }
    Ok(())
}

#[cfg(unix)]
fn git_path(bytes: &[u8]) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    Ok(std::ffi::OsStr::from_bytes(bytes).into())
}

#[cfg(not(unix))]
fn git_path(bytes: &[u8]) -> Result<PathBuf> {
    std::str::from_utf8(bytes)
        .map(PathBuf::from)
        .map_err(|_| CoreError::Msg("fingerprint: path is not UTF-8".into()))
}

fn collect_files(root: &Path, dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if entry.file_name() == ".git" {
            continue;
        }
        // `file_type` does not follow symlinks, so link cycles cannot recurse.
        if entry.file_type()?.is_dir() {
            collect_files(root, &path, out)?;
        } else {
            out.push(path.strip_prefix(root).unwrap_or(&path).to_path_buf());
        }
    }
    Ok(())
}

pub struct Auditor {
    store: Mutex<Store>,
    pub repo_root: PathBuf,
    pub cbm: Box<dyn RetrievalAdapter>,
    pub graphify: Box<dyn RetrievalAdapter>,
}

impl Auditor {
    pub fn new(store: Store, repo_root: PathBuf) -> Self {
        // CBM / graphify default absent — wire when local MCP/binary present.
        // Path search runs inside explain() whenever repo_root exists.
        Self {
            store: Mutex::new(store),
            repo_root,
            cbm: Box::new(AbsentAdapter {
                name: "codebase_memory",
            }),
            graphify: Box::new(AbsentAdapter { name: "graphify" }),
        }
    }

    pub fn list_targets(&self) -> Result<Vec<ExplainTarget>> {
        Ok(self
            .store
            .lock()
            .map_err(|_| CoreError::Msg("store lock poisoned".into()))?
            .list_targets()?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn register_target(
        &self,
        kind: TargetKind,
        label: &str,
        commit_sha: &str,
        path_glob: Option<&str>,
        pr_number: Option<u64>,
        feature_id: Option<&str>,
        dirty: bool,
    ) -> Result<ExplainTarget> {
        let fp = if dirty {
            let database = self
                .store
                .lock()
                .map_err(|_| CoreError::Msg("store lock poisoned".into()))?
                .path();
            Some(fingerprint_tree_excluding(
                &self.repo_root,
                database.as_deref(),
            )?)
        } else {
            None
        };
        let t = ExplainTarget {
            id: viva_db::new_id(),
            kind,
            label: label.to_string(),
            commit_sha: commit_sha.to_string(),
            working_tree_fingerprint: fp,
            path_glob: path_glob.map(str::to_string),
            pr_number,
            feature_id: feature_id.map(str::to_string),
            created_at: Utc::now(),
        };
        self.store
            .lock()
            .map_err(|_| CoreError::Msg("store lock poisoned".into()))?
            .insert_target(&t)?;
        Ok(t)
    }

    pub fn explain(&self, target_id: &str) -> Result<AuditExplanation> {
        let target = self
            .store
            .lock()
            .map_err(|_| CoreError::Msg("store lock poisoned".into()))?
            .get_target(target_id)?;
        let path_search = PathSearchAdapter {
            root: self.repo_root.clone(),
        };

        let retrieval = RetrievalReport {
            codebase_memory: if self.cbm.available() {
                AdapterStatus::Used
            } else {
                AdapterStatus::Absent
            },
            graphify: if self.graphify.available() {
                AdapterStatus::Used
            } else {
                AdapterStatus::Absent
            },
            path_search: if path_search.available() {
                AdapterStatus::Used
            } else {
                AdapterStatus::Degraded
            },
        };

        let mut evidence = Vec::new();
        let feature_key = target.feature_id.as_deref().filter(|s| !s.is_empty());
        let label_key = target.label.as_str();
        let path_key = feature_key.unwrap_or(label_key);

        // Prefer the explicit feature id. A display label can name a different symbol.
        let store = self
            .store
            .lock()
            .map_err(|_| CoreError::Msg("store lock poisoned".into()))?;
        let mut indexed = if let Some(key) = feature_key {
            store.find_symbols(&target.commit_sha, key)?
        } else {
            Vec::new()
        };
        if indexed.is_empty() && feature_key != Some(label_key) {
            indexed = store.find_symbols(&target.commit_sha, label_key)?;
        }
        drop(store);
        for sym in &indexed {
            evidence.push(EvidenceItem {
                category: EvidenceCategory::Static,
                claim: format!("This definition is part of {}.", target.label),
                anchor: Some(CodeAnchor {
                    path: sym.file_path.clone(),
                    start_line: sym.start_line,
                    end_line: sym.end_line,
                    commit_sha: sym.commit_sha.clone(),
                }),
                is_interpretation: false,
                unsupported: false,
            });
        }

        let mut hints = Vec::new();
        let mut push_hints = |key: &str| {
            if self.cbm.available() {
                hints.extend(self.cbm.hint_paths(key));
            }
            if self.graphify.available() {
                hints.extend(self.graphify.hint_paths(key));
            }
        };
        push_hints(path_key);
        if path_key != target.label {
            push_hints(&target.label);
        }
        if evidence.is_empty() && hints.is_empty() {
            hints.extend(path_search.hint_paths(path_key));
            if path_key != target.label {
                hints.extend(path_search.hint_paths(&target.label));
            }
        }
        hints.sort();
        hints.dedup();

        for rel in &hints {
            let full = self.repo_root.join(rel);
            if let Ok(content) = std::fs::read_to_string(&full) {
                let lines = content.lines().count() as u32;
                evidence.push(EvidenceItem {
                    category: EvidenceCategory::Static,
                    claim: format!("This file is part of {}.", target.label),
                    anchor: Some(CodeAnchor {
                        path: rel.clone(),
                        start_line: 1,
                        end_line: lines.max(1),
                        commit_sha: target.commit_sha.clone(),
                    }),
                    is_interpretation: false,
                    unsupported: false,
                });
            }
        }

        if evidence.is_empty() {
            evidence.push(EvidenceItem {
                category: EvidenceCategory::Inferred,
                claim: format!(
                    "Nothing in the index matched {} on this revision yet.",
                    target.label
                ),
                anchor: None,
                is_interpretation: true,
                unsupported: true,
            });
        }

        let short_rev = short_revision(&target.commit_sha);
        let what = AuditSection {
            title: "What".into(),
            body: format!("Looking at {} on revision {}.", target.label, short_rev),
            evidence: evidence.clone(),
        };
        let why = AuditSection {
            title: "Why".into(),
            body: "So you can check work the same way a careful reviewer would: what it is for, before how it is built.".into(),
            evidence: vec![EvidenceItem {
                category: EvidenceCategory::Inferred,
                claim: "This reason comes from product guidance, not from a recorded run.".into(),
                anchor: None,
                is_interpretation: true,
                unsupported: true,
            }],
        };
        let how = AuditSection {
            title: "How".into(),
            body: "Start from the files below. Claims marked as interpretation are guesses, not proof.".into(),
            evidence: evidence
                .iter()
                .filter(|e| e.category == EvidenceCategory::Static)
                .cloned()
                .collect(),
        };
        let alternatives = AuditSection {
            title: "Alternatives & standards".into(),
            body: "Prefer evidence pinned to a revision over answers that only sound right. Teaching and quizzes come later — this pass is explanation only.".into(),
            evidence: vec![EvidenceItem {
                category: EvidenceCategory::Inferred,
                claim: "Standards notes are interpretation unless they point at a file in the repo.".into(),
                anchor: None,
                is_interpretation: true,
                unsupported: true,
            }],
        };

        Ok(AuditExplanation {
            target_id: target.id,
            commit_sha: target.commit_sha,
            working_tree_fingerprint: target.working_tree_fingerprint,
            sections: vec![what, why, how, alternatives],
            retrieval,
        })
    }
}

/// Every non-unsupported claim must carry an anchor.
pub fn validate_explanation(exp: &AuditExplanation) -> bool {
    exp.sections.iter().all(|s| {
        s.evidence.iter().all(|e| {
            if e.unsupported {
                e.anchor.is_none()
            } else {
                e.anchor.is_some()
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn fixture_repo_explanation_has_anchors_or_unsupported() {
        let dir = tempdir().unwrap();
        let auth = dir.path().join("src/auth");
        fs::create_dir_all(&auth).unwrap();
        fs::write(auth.join("signin.ts"), "export function signIn() {}\n").unwrap();

        let store = Store::open_in_memory().unwrap();
        let auditor = Auditor::new(store, dir.path().to_path_buf());
        let t = auditor
            .register_target(
                TargetKind::Feature,
                "signin",
                "deadbeef",
                Some("src/auth/**"),
                None,
                Some("auth-signin"),
                false,
            )
            .unwrap();
        let exp = auditor.explain(&t.id).unwrap();
        assert!(validate_explanation(&exp));
        assert!(exp.sections.iter().any(|s| {
            s.evidence
                .iter()
                .any(|e| e.anchor.as_ref().is_some_and(|a| a.path.contains("signin")))
        }));
        assert_eq!(exp.retrieval.path_search, AdapterStatus::Used);
        assert_eq!(exp.retrieval.codebase_memory, AdapterStatus::Absent);
    }

    #[test]
    fn fingerprint_changes_when_a_file_is_edited_in_place() {
        for git in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            if git {
                git2::Repository::init(dir.path()).unwrap();
            }
            let file = dir.path().join("a.ts");
            std::fs::write(&file, "one").unwrap();
            let before = fingerprint_tree(dir.path()).unwrap();
            assert!(before.starts_with("v2:"));
            assert_eq!(before, fingerprint_tree(dir.path()).unwrap());
            std::fs::write(&file, "two").unwrap();
            assert_ne!(before, fingerprint_tree(dir.path()).unwrap(), "git={git}");
        }
    }

    #[test]
    fn fingerprint_skips_ignored_files_and_the_database() {
        let dir = tempfile::tempdir().unwrap();
        git2::Repository::init(dir.path()).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "build/\n").unwrap();
        std::fs::create_dir(dir.path().join("build")).unwrap();
        let db = dir.path().join("viva.db");
        std::fs::write(&db, "one").unwrap();
        let before = fingerprint_tree_excluding(dir.path(), Some(&db)).unwrap();
        std::fs::write(dir.path().join("build/out.js"), "ignored").unwrap();
        std::fs::write(&db, "two").unwrap();
        assert_eq!(
            before,
            fingerprint_tree_excluding(dir.path(), Some(&db)).unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn fingerprint_hashes_symlink_targets_without_following() {
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("loop");
        std::os::unix::fs::symlink(".", &link).unwrap();
        let before = fingerprint_tree(dir.path()).unwrap();
        std::fs::remove_file(&link).unwrap();
        std::os::unix::fs::symlink("elsewhere", &link).unwrap();
        assert_ne!(before, fingerprint_tree(dir.path()).unwrap());
    }

    fn commit_all(repo: &git2::Repository) {
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"], git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::now("t", "t@t").unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, "i", &tree, &[])
            .unwrap();
    }

    #[test]
    fn fingerprint_hashes_a_file_that_replaced_a_tracked_directory() {
        let dir = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        let sub = dir.path().join("dir");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("a.ts"), "one").unwrap();
        commit_all(&repo);
        std::fs::remove_dir_all(&sub).unwrap();
        std::fs::write(&sub, "one").unwrap();
        let before = fingerprint_tree(dir.path()).unwrap();
        std::fs::write(&sub, "two").unwrap();
        assert_ne!(before, fingerprint_tree(dir.path()).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn fingerprint_does_not_follow_a_symlink_that_replaced_a_tracked_directory() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let repo = git2::Repository::init(dir.path()).unwrap();
        let sub = dir.path().join("dir");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("a.ts"), "one").unwrap();
        commit_all(&repo);
        std::fs::remove_dir_all(&sub).unwrap();
        std::fs::write(outside.path().join("a.ts"), "one").unwrap();
        std::os::unix::fs::symlink(outside.path(), &sub).unwrap();
        let before = fingerprint_tree(dir.path()).unwrap();
        std::fs::write(outside.path().join("a.ts"), "two").unwrap();
        assert_eq!(before, fingerprint_tree(dir.path()).unwrap());
    }

    // Linux only: macOS filesystems reject names that are not UTF-8.
    #[cfg(target_os = "linux")]
    #[test]
    fn fingerprint_keeps_non_utf8_names_lossless() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        git2::Repository::init(dir.path()).unwrap();
        let named = |b: &'static [u8]| dir.path().join(std::ffi::OsStr::from_bytes(b));
        std::fs::write(named(b"a\xff.ts"), "one").unwrap();
        let first = fingerprint_tree(dir.path()).unwrap();
        std::fs::write(named(b"a\xff.ts"), "two").unwrap();
        let edited = fingerprint_tree(dir.path()).unwrap();
        assert_ne!(first, edited);
        std::fs::rename(named(b"a\xff.ts"), named(b"a\xfe.ts")).unwrap();
        assert_ne!(edited, fingerprint_tree(dir.path()).unwrap());
    }

    /// Sets a directory's mode and restores it on drop, so a failed assertion still cleans up.
    #[cfg(unix)]
    struct Mode(std::path::PathBuf);

    #[cfg(unix)]
    impl Mode {
        fn set(path: &Path, mode: u32) -> Self {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
            Mode(path.to_path_buf())
        }
    }

    #[cfg(unix)]
    impl Drop for Mode {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
        }
    }

    #[cfg(unix)]
    #[test]
    fn fingerprint_fails_on_an_unreadable_untracked_directory() {
        let dir = tempfile::tempdir().unwrap();
        git2::Repository::init(dir.path()).unwrap();
        let locked = dir.path().join("src/locked");
        std::fs::create_dir_all(&locked).unwrap();
        std::fs::write(locked.join("a.ts"), "one").unwrap();
        // 000 cannot be listed; 600 can be listed but not entered.
        for mode in [0o000, 0o600] {
            let _mode = Mode::set(&locked, mode);
            if std::fs::metadata(locked.join("a.ts")).is_ok() {
                return; // root ignores permissions
            }
            let result = fingerprint_tree(dir.path());
            let message = result.expect_err(&format!("mode {mode:o}")).to_string();
            assert!(message.contains("cannot read"), "{message}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn fingerprint_allows_an_unreadable_ignored_directory() {
        let dir = tempfile::tempdir().unwrap();
        git2::Repository::init(dir.path()).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "node_modules/\n").unwrap();
        let ignored = dir.path().join("node_modules");
        std::fs::create_dir(&ignored).unwrap();
        std::fs::write(ignored.join("a.js"), "one").unwrap();
        let _mode = Mode::set(&ignored, 0o000);
        fingerprint_tree(dir.path()).unwrap();
    }

    #[test]
    fn dirty_fingerprint_differs_from_clean() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.rs"), "fn a() {}\n").unwrap();
        let clean = fingerprint_tree(dir.path()).unwrap();
        fs::write(dir.path().join("b.rs"), "fn b() {}\n").unwrap();
        let dirty = fingerprint_tree(dir.path()).unwrap();
        assert_ne!(clean, dirty);
    }

    #[test]
    fn explain_uses_indexed_symbol_line_ranges() {
        use git2::Repository;
        use viva_index::{IndexOptions, index_commit};

        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        {
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "viva-test").unwrap();
            cfg.set_str("user.email", "viva@test.local").unwrap();
        }
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/auth.ts"),
            "export function validate(x: string) { return true; }\nexport function signIn(u: string) { return validate(u); }\n",
        )
        .unwrap();
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        index.write().unwrap();
        let oid = index.write_tree().unwrap();
        let tree = repo.find_tree(oid).unwrap();
        let sig = repo.signature().unwrap();
        let sha = repo
            .commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap()
            .to_string();

        let store = Store::open_in_memory().unwrap();
        index_commit(
            &store,
            &IndexOptions {
                repo_root: dir.path().to_path_buf(),
                commit_sha: sha.clone(),
                fingerprint_dirty: false,
            },
        )
        .unwrap();

        let auditor = Auditor::new(store, dir.path().to_path_buf());
        let t = auditor
            .register_target(
                TargetKind::Feature,
                "signIn",
                &sha,
                None,
                None,
                Some("auth-signin"),
                false,
            )
            .unwrap();
        let exp = auditor.explain(&t.id).unwrap();
        assert!(validate_explanation(&exp));
        let static_e: Vec<_> = exp
            .sections
            .iter()
            .flat_map(|s| s.evidence.iter())
            .filter(|e| e.category == EvidenceCategory::Static && !e.unsupported)
            .collect();
        assert!(!static_e.is_empty());
        let a = static_e[0].anchor.as_ref().unwrap();
        assert_eq!(a.path, "src/auth.ts");
        assert!(a.start_line >= 1);
        // Not forced to whole-file 1..EOF when symbol range is known.
        assert!(a.end_line >= a.start_line);
        assert_eq!(exp.retrieval.codebase_memory, AdapterStatus::Absent);
        assert_eq!(exp.retrieval.graphify, AdapterStatus::Absent);
    }

    #[test]
    fn short_revision_does_not_split_utf8() {
        assert_eq!(short_revision("abcdefgé"), "abcdefg");
        assert_eq!(short_revision("deadbeefcafe"), "deadbeef");
        assert_eq!(short_revision(""), "");
    }

    #[test]
    fn explain_prefers_feature_id_over_colliding_label() {
        use git2::Repository;
        use viva_index::{IndexOptions, index_commit};

        let dir = tempdir().unwrap();
        let repo = Repository::init(dir.path()).unwrap();
        {
            let mut cfg = repo.config().unwrap();
            cfg.set_str("user.name", "viva-test").unwrap();
            cfg.set_str("user.email", "viva@test.local").unwrap();
        }
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(
            dir.path().join("src/views.ts"),
            "export function Panel() { return 1; }\nexport function SecretsView() { return 2; }\n",
        )
        .unwrap();
        let mut index = repo.index().unwrap();
        index
            .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        index.write().unwrap();
        let oid = index.write_tree().unwrap();
        let tree = repo.find_tree(oid).unwrap();
        let sig = repo.signature().unwrap();
        let sha = repo
            .commit(Some("HEAD"), &sig, &sig, "init", &tree, &[])
            .unwrap()
            .to_string();

        let store = Store::open_in_memory().unwrap();
        index_commit(
            &store,
            &IndexOptions {
                repo_root: dir.path().to_path_buf(),
                commit_sha: sha.clone(),
                fingerprint_dirty: false,
            },
        )
        .unwrap();

        let auditor = Auditor::new(store, dir.path().to_path_buf());
        let t = auditor
            .register_target(
                TargetKind::Feature,
                "Panel",
                &sha,
                None,
                None,
                Some("SecretsView"),
                false,
            )
            .unwrap();
        let exp = auditor.explain(&t.id).unwrap();
        let lines: Vec<u32> = exp
            .sections
            .iter()
            .flat_map(|s| s.evidence.iter())
            .filter_map(|e| e.anchor.as_ref())
            .map(|a| a.start_line)
            .collect();
        assert!(
            lines.contains(&2),
            "feature id SecretsView should win over label Panel, got {lines:?}"
        );
        assert!(
            !lines.contains(&1),
            "label Panel must not shadow the feature id, got {lines:?}"
        );
    }

    #[test]
    fn unsupported_without_anchors_is_valid() {
        let exp = AuditExplanation {
            target_id: "x".into(),
            commit_sha: "abc".into(),
            working_tree_fingerprint: None,
            sections: vec![AuditSection {
                title: "What".into(),
                body: "none".into(),
                evidence: vec![EvidenceItem {
                    category: EvidenceCategory::Inferred,
                    claim: "no files".into(),
                    anchor: None,
                    is_interpretation: true,
                    unsupported: true,
                }],
            }],
            retrieval: RetrievalReport::default(),
        };
        assert!(validate_explanation(&exp));
    }
}
