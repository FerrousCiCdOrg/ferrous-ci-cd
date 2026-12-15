//! [`FsWorkspaceInspector`]: source identity of a workspace (spec 08,
//! "Source identity").
//!
//! With Git (the root is the top of a working tree, a linked worktree
//! included), the digest covers every tracked file as the working tree holds
//! it plus every untracked file that is not ignored, so uncommitted changes
//! count. Without Git, it covers every regular file under the root except
//! those matched by `.gitignore` files, read with Git's rules. `.git/` and
//! `.ferrous/state/` are always excluded; files are hashed as streams;
//! symbolic links contribute their target string. The walk runs on Tokio's
//! blocking pool.

use crate::domain::execution::identity::{hex, SourceDigestBuilder, SourceMode};
use crate::domain::execution::{SourceIdentity, Vcs, WorkspaceInspectionError, WorkspaceInspector};
use async_trait::async_trait;
use git2::{Repository, RepositoryOpenFlags, StatusOptions};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

/// Paths (relative, `/`-separated) never part of the source.
const EXCLUDED_PREFIXES: [&str; 2] = [".git/", ".ferrous/state/"];

/// Computes source identity from the filesystem and Git.
#[derive(Debug, Clone, Copy, Default)]
pub struct FsWorkspaceInspector;

impl FsWorkspaceInspector {
    /// A new inspector.
    pub fn new() -> Self {
        Self
    }

    /// The workspace root for `dir` (spec 08, "Workspace"): the top level of
    /// the Git working tree that contains it (a linked worktree is its own
    /// workspace), or `dir` itself without one; canonicalized.
    ///
    /// # Errors
    ///
    /// `dir` cannot be resolved.
    pub fn resolve_root(dir: &Path) -> Result<PathBuf, WorkspaceInspectionError> {
        let dir = fs::canonicalize(dir)
            .map_err(|e| WorkspaceInspectionError(format!("resolve {}: {e}", dir.display())))?;
        let root = Repository::discover(&dir)
            .ok()
            .and_then(|repo| repo.workdir().map(Path::to_path_buf))
            .unwrap_or_else(|| dir.clone());
        fs::canonicalize(&root)
            .map_err(|e| WorkspaceInspectionError(format!("resolve {}: {e}", root.display())))
    }

    /// The current branch of the workspace at `root`, without computing the
    /// source digest: `None` without Git, on a detached `HEAD`, or when the
    /// repository cannot be read. Plans evaluate `when.branch` against it
    /// (spec 08, "Conditions"). Blocking; call it off the async workers.
    pub fn current_branch(root: &Path) -> Option<String> {
        let repo = open_repository(root)?;
        current_branch(&repo)
    }
}

/// The branch `HEAD` points at, if it is symbolic.
fn current_branch(repo: &Repository) -> Option<String> {
    repo.find_reference("HEAD")
        .ok()
        .and_then(|r| r.symbolic_target().ok().flatten().map(str::to_string))
        .and_then(|t| t.strip_prefix("refs/heads/").map(str::to_string))
}

#[async_trait]
impl WorkspaceInspector for FsWorkspaceInspector {
    async fn identity(&self, root: &Path) -> Result<SourceIdentity, WorkspaceInspectionError> {
        let root = root.to_path_buf();
        tokio::task::spawn_blocking(move || identity(&root))
            .await
            .map_err(|e| WorkspaceInspectionError(e.to_string()))?
    }

    async fn digest(&self, root: &Path) -> Result<String, WorkspaceInspectionError> {
        let root = root.to_path_buf();
        tokio::task::spawn_blocking(move || {
            let root = canonical(&root)?;
            match open_repository(&root) {
                Some(repo) => git_digest(&repo, &root),
                None => plain_digest(&root),
            }
        })
        .await
        .map_err(|e| WorkspaceInspectionError(e.to_string()))?
    }
}

fn canonical(root: &Path) -> Result<PathBuf, WorkspaceInspectionError> {
    fs::canonicalize(root)
        .map_err(|e| WorkspaceInspectionError(format!("resolve {}: {e}", root.display())))
}

/// The repository whose working tree top is exactly `root`.
fn open_repository(root: &Path) -> Option<Repository> {
    let repo = Repository::open_ext(
        root,
        RepositoryOpenFlags::NO_SEARCH,
        std::iter::empty::<&str>(),
    )
    .ok()?;
    let workdir = fs::canonicalize(repo.workdir()?).ok()?;
    (workdir == root).then_some(repo)
}

fn identity(root: &Path) -> Result<SourceIdentity, WorkspaceInspectionError> {
    let root = canonical(root)?;
    let workspace_root = root.display().to_string();
    let Some(repo) = open_repository(&root) else {
        return Ok(SourceIdentity {
            workspace_root,
            vcs: Vcs::None,
            head: None,
            branch: None,
            dirty: false,
            digest: plain_digest(&root)?,
            digest_at_finish: None,
            changed_during_run: false,
        });
    };
    let head = repo
        .head()
        .ok()
        .and_then(|h| h.peel_to_commit().ok())
        .map(|c| c.id().to_string());
    let branch = current_branch(&repo);
    let dirty = !repo
        .statuses(Some(&mut status_options()))
        .map_err(|e| git_error(&e))?
        .iter()
        .all(|entry| entry.path().is_ok_and(is_excluded));
    Ok(SourceIdentity {
        workspace_root,
        vcs: Vcs::Git,
        head,
        branch,
        dirty,
        digest: git_digest(&repo, &root)?,
        digest_at_finish: None,
        changed_during_run: false,
    })
}

fn status_options() -> StatusOptions {
    let mut options = StatusOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false)
        .exclude_submodules(true);
    options
}

fn git_error(error: &git2::Error) -> WorkspaceInspectionError {
    WorkspaceInspectionError(format!("git: {}", error.message()))
}

fn is_excluded(path: &str) -> bool {
    EXCLUDED_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix) || Some(path) == prefix.strip_suffix('/'))
}

/// Tracked files (as the working tree holds them) plus untracked files that
/// are not ignored.
fn git_digest(repo: &Repository, root: &Path) -> Result<String, WorkspaceInspectionError> {
    let index = repo.index().map_err(|e| git_error(&e))?;
    let mut builder = SourceDigestBuilder::new();
    // Paths are bytes in Git; a name that is not UTF-8 is still read from
    // the filesystem by its bytes (only its digest key is lossy).
    let mut seen = BTreeSet::new();
    for entry in index.iter() {
        let path = String::from_utf8_lossy(&entry.path).into_owned();
        if is_excluded(&path) || !seen.insert(entry.path.clone()) {
            continue;
        }
        if entry.mode == 0o160_000 {
            builder.add(path, SourceMode::Submodule, entry.id.to_string());
            continue;
        }
        add_file(&mut builder, &root.join(git_path(&entry.path)), path)?;
    }
    let statuses = repo
        .statuses(Some(&mut status_options()))
        .map_err(|e| git_error(&e))?;
    for entry in statuses.iter() {
        if !entry.status().contains(git2::Status::WT_NEW) {
            continue;
        }
        let bytes = entry.path_bytes();
        let path = String::from_utf8_lossy(bytes).into_owned();
        if is_excluded(&path) || !seen.insert(bytes.to_vec()) {
            continue;
        }
        add_file(&mut builder, &root.join(git_path(bytes)), path)?;
    }
    Ok(builder.finish())
}

/// Every regular file and link under `root` not ignored by `.gitignore`
/// files (Git's rules, no global or repository excludes).
fn plain_digest(root: &Path) -> Result<String, WorkspaceInspectionError> {
    let mut builder = SourceDigestBuilder::new();
    let walker = ignore::WalkBuilder::new(root)
        .hidden(false)
        .parents(false)
        .ignore(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(false)
        .require_git(false)
        .follow_links(false)
        // Never descend into excluded directories (`.git/` can be large).
        .filter_entry({
            let root = root.to_path_buf();
            move |entry| {
                entry
                    .path()
                    .strip_prefix(&root)
                    .map_or(true, |relative| !is_excluded(&relative_name(relative)))
            }
        })
        .build();
    for entry in walker {
        let entry = entry.map_err(|e| WorkspaceInspectionError(e.to_string()))?;
        let Some(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_dir() {
            continue;
        }
        let Ok(relative) = entry.path().strip_prefix(root) else {
            continue;
        };
        let path = relative_name(relative);
        if is_excluded(&path) {
            continue;
        }
        add_file(&mut builder, entry.path(), path)?;
    }
    Ok(builder.finish())
}

/// A relative path as a `/`-separated name.
fn relative_name(relative: &Path) -> String {
    relative
        .components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// A path from Git (bytes) as a filesystem path.
#[cfg(unix)]
fn git_path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
}

/// A path from Git (bytes) as a filesystem path (UTF-8 on Windows).
#[cfg(not(unix))]
fn git_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

/// Hash the entry at `full` as the working tree holds it under the digest
/// key `path`; a tracked file that was deleted contributes nothing.
fn add_file(
    builder: &mut SourceDigestBuilder,
    full: &Path,
    path: String,
) -> Result<(), WorkspaceInspectionError> {
    let meta = match fs::symlink_metadata(full) {
        Ok(meta) => meta,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(WorkspaceInspectionError(format!(
                "stat {}: {e}",
                full.display()
            )))
        }
    };
    if meta.file_type().is_symlink() {
        let target = fs::read_link(full)
            .map_err(|e| WorkspaceInspectionError(format!("read link {}: {e}", full.display())))?;
        let digest = Sha256::digest(target.to_string_lossy().as_bytes());
        builder.add(path, SourceMode::Symlink, hex(&digest));
        return Ok(());
    }
    if !meta.is_file() {
        return Ok(());
    }
    let mode = if is_executable(&meta) {
        SourceMode::Executable
    } else {
        SourceMode::File
    };
    // Deleted since the stat (a build running beside the run): like a file
    // that was never there.
    if let Some(content) = hash_file(full)? {
        builder.add(path, mode, content);
    }
    Ok(())
}

#[cfg(unix)]
fn is_executable(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn is_executable(_meta: &fs::Metadata) -> bool {
    false
}

/// The hex SHA-256 of a file's content, `None` when it no longer exists.
fn hash_file(path: &Path) -> Result<Option<String>, WorkspaceInspectionError> {
    let error =
        |e: std::io::Error| WorkspaceInspectionError(format!("read {}: {e}", path.display()));
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(error(e)),
    };
    let mut hasher = Sha256::new();
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).map_err(error)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(Some(hex(&hasher.finalize())))
}

// Windows execution is deferred (spec 08, D11); path canonicalization
// differs there.
#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_file_deleted_before_it_is_read_counts_as_absent() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(hash_file(&dir.path().join("gone")).unwrap(), None);
    }

    fn write(root: &Path, path: &str, content: &str) {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, content).unwrap();
    }

    #[tokio::test]
    async fn without_git_gitignore_rules_apply_and_state_is_excluded() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        write(&root, "src/main.rs", "fn main() {}");
        write(&root, ".gitignore", "target/\n");
        let inspector = FsWorkspaceInspector::new();
        let identity = inspector.identity(&root).await.unwrap();
        assert_eq!(identity.vcs, Vcs::None);
        assert!(identity.head.is_none());

        write(&root, "target/out.bin", "build output");
        write(&root, ".ferrous/state/runs/x/run.json", "{}");
        assert_eq!(
            inspector.digest(&root).await.unwrap(),
            identity.digest,
            "ignored files and run state do not count"
        );
        write(&root, "src/lib.rs", "pub fn f() {}");
        assert_ne!(inspector.digest(&root).await.unwrap(), identity.digest);
    }

    #[tokio::test]
    async fn with_git_uncommitted_and_untracked_files_count() {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let repo = Repository::init(&root).unwrap();
        write(&root, "a.txt", "one");
        write(&root, ".gitignore", "ignored.txt\n");
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("a.txt")).unwrap();
        index.add_path(Path::new(".gitignore")).unwrap();
        index.write().unwrap();

        let inspector = FsWorkspaceInspector::new();
        let start = inspector.identity(&root).await.unwrap();
        assert_eq!(start.vcs, Vcs::Git);
        assert!(start.head.is_none(), "no commit yet");
        assert!(start.dirty, "staged but uncommitted");

        write(&root, "ignored.txt", "x");
        assert_eq!(inspector.digest(&root).await.unwrap(), start.digest);
        write(&root, "a.txt", "two");
        let modified = inspector.digest(&root).await.unwrap();
        assert_ne!(modified, start.digest, "uncommitted edits count");
        write(&root, "new.txt", "untracked");
        assert_ne!(inspector.digest(&root).await.unwrap(), modified);

        let nested = root.join("sub");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(FsWorkspaceInspector::resolve_root(&nested).unwrap(), root);
    }

    /// Linux file names are bytes; macOS (APFS) refuses names that are not
    /// UTF-8, so this runs on Linux only.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn files_whose_names_are_not_utf8_still_count() {
        use std::os::unix::ffi::OsStrExt;
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9.txt");
        let inspector = FsWorkspaceInspector::new();

        // Without Git.
        fs::write(root.join(name), "one").unwrap();
        let start = inspector.digest(&root).await.unwrap();
        fs::write(root.join(name), "two").unwrap();
        assert_ne!(inspector.digest(&root).await.unwrap(), start);

        // With Git: untracked, then tracked.
        let repo = Repository::init(&root).unwrap();
        let untracked = inspector.digest(&root).await.unwrap();
        fs::write(root.join(name), "three").unwrap();
        assert_ne!(inspector.digest(&root).await.unwrap(), untracked);
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(name)).unwrap();
        index.write().unwrap();
        let tracked = inspector.digest(&root).await.unwrap();
        fs::write(root.join(name), "four").unwrap();
        assert_ne!(inspector.digest(&root).await.unwrap(), tracked);
    }
}
