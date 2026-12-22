use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use bucket_core::fold::{GitMerger, MergeTreeOutcome};
use bucket_core::types::{BranchName, GitOid, RemoteName, RepoId};
use thiserror::Error;

/// Errors produced by local Git plumbing and checkout operations.
#[derive(Debug, Error)]
pub enum GitError {
    #[error("failed to execute git {command}: {source}")]
    Spawn {
        command: String,
        #[source]
        source: std::io::Error,
    },

    #[error("git {command} exited with status {code}: {stderr}")]
    CommandFailed {
        command: String,
        code: i32,
        stderr: String,
    },

    #[error("git {command} produced invalid UTF-8 output")]
    InvalidUtf8 { command: String },

    #[error("git {command} returned invalid object ID '{raw}': {detail}")]
    InvalidOid {
        command: String,
        raw: String,
        detail: String,
    },

    #[error("checkout target '{path}' already exists and is not empty")]
    OutputDirNotEmpty { path: PathBuf },

    #[error("filesystem error at '{path}': {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("tree verification mismatch: expected {expected}, materialized {actual}")]
    TreeMismatch { expected: GitOid, actual: GitOid },

    #[error("checkout verification failed: {detail}")]
    CheckoutVerificationFailed { detail: String },

    #[error("path '{0}' is not valid UTF-8")]
    NonUtf8Path(PathBuf),
}

/// Read-only / isolated-index Git CLI adapter implementing [`GitMerger`].
#[derive(Debug, Clone)]
pub struct GitCli {
    git_dir: PathBuf,
}

/// RAII temporary directory created atomically with `0700` mode on Unix and deleted on drop.
#[derive(Debug)]
pub struct TempDirGuard {
    path: PathBuf,
}

struct OutDirRollbackGuard<'a> {
    out_dir: &'a Path,
    created_by_us: bool,
    committed: bool,
}

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const MAX_TEMP_CREATE_ATTEMPTS: usize = 64;

const DETERMINISTIC_COMMIT_ENV: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "git-bucket"),
    ("GIT_AUTHOR_EMAIL", "git-bucket@local"),
    ("GIT_COMMITTER_NAME", "git-bucket"),
    ("GIT_COMMITTER_EMAIL", "git-bucket@local"),
    ("GIT_AUTHOR_DATE", "1970-01-01T00:00:00Z"),
    ("GIT_COMMITTER_DATE", "1970-01-01T00:00:00Z"),
];

impl GitCli {
    /// Resolves the Git directory for a working tree or bare repository.
    ///
    /// # Errors
    /// Returns [`GitError`] if `repo_path` is not a valid Git repository or `git` cannot run.
    pub fn open(repo_path: &Path) -> Result<Self, GitError> {
        let output = Command::new("git")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .arg("-C")
            .arg(repo_path)
            .args(["rev-parse", "--path-format=absolute", "--git-dir"])
            .output()
            .map_err(|source| GitError::Spawn {
                command: "rev-parse --git-dir".to_string(),
                source,
            })?;
        let code = output.status.code().unwrap_or(-1);
        if code != 0 {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(GitError::CommandFailed {
                command: "rev-parse --git-dir".to_string(),
                code,
                stderr,
            });
        }
        let raw = String::from_utf8(output.stdout).map_err(|_| GitError::InvalidUtf8 {
            command: "rev-parse --git-dir".to_string(),
        })?;
        Ok(Self {
            git_dir: PathBuf::from(raw.trim()),
        })
    }

    /// Resolves a revision (branch, tag, or SHA) to a commit OID.
    ///
    /// # Errors
    /// Returns [`GitError`] if the revision cannot be resolved to a commit.
    pub fn rev_parse_commit(&self, rev: &str) -> Result<GitOid, GitError> {
        let spec = format!("{rev}^{{commit}}");
        let raw = self.run_ok_stdout(&["rev-parse", "--verify", &spec], &[])?;
        parse_oid("rev-parse", &raw)
    }

    /// Checks whether a commit object exists in the local Git object store.
    ///
    /// # Errors
    /// Returns [`GitError::Spawn`] if `git` cannot be executed.
    pub fn commit_exists(&self, oid: &GitOid) -> Result<bool, GitError> {
        let spec = format!("{oid}^{{commit}}");
        let (code, _, _) = self.run_raw(&["cat-file", "-e", &spec], &[])?;
        Ok(code == 0)
    }

    /// Resolves a ref to its commit OID if it exists, returning `None` when absent.
    #[must_use]
    pub fn try_rev_parse_ref(&self, full_ref: &str) -> Option<GitOid> {
        let raw = self
            .run_ok_stdout(&["rev-parse", "--verify", "--quiet", full_ref], &[])
            .ok()?;
        GitOid::new(raw).ok()
    }

    /// Lists all local branches in `refs/heads/` as `(BranchName, GitOid)` pairs.
    ///
    /// # Errors
    /// Returns [`GitError`] if `git for-each-ref` fails.
    pub fn list_local_branches(&self) -> Result<Vec<(BranchName, GitOid)>, GitError> {
        let (code, stdout, stderr) = self.run_raw(
            &[
                "for-each-ref",
                "--format=%(refname:lstrip=2)%00%(objectname)%00",
                "refs/heads",
            ],
            &[],
        )?;
        if code != 0 {
            return Err(GitError::CommandFailed {
                command: "for-each-ref refs/heads".to_string(),
                code,
                stderr,
            });
        }
        let mut results = Vec::new();
        let mut parts = stdout.split(|&b| b == 0);
        while let Some(name_bytes) = parts.next() {
            if name_bytes.is_empty() {
                continue;
            }
            let Some(oid_bytes) = parts.next() else {
                break;
            };
            let name_raw = String::from_utf8_lossy(name_bytes);
            let oid_raw = String::from_utf8_lossy(oid_bytes);
            if let (Ok(branch), Ok(oid)) = (
                BranchName::new(name_raw.trim()),
                GitOid::new(oid_raw.trim()),
            ) {
                results.push((branch, oid));
            }
        }
        Ok(results)
    }

    /// Attempts to infer a repository identifier (`owner/repo` or `group/sub/repo`) from `remote.origin.url`.
    #[must_use]
    pub fn infer_repo_id(&self) -> Option<RepoId> {
        let url = self
            .run_ok_stdout(&["remote", "get-url", "origin"], &[])
            .ok()?;
        parse_repo_id_from_url(&url)
    }

    /// Materializes `tree_sha` into an empty `out_dir` using an isolated temporary index file
    /// inside a private `TempDirGuard` (never touching the repository's working tree or index),
    /// forces `core.autocrlf=false`, verifies `write-tree`, `diff-files`, and `ls-files --others`
    /// directly against `checkout.idx` (safe with submodules and cross-platform modes), and rolls
    /// back `out_dir` (removing freshly created dirs or cleaning pre-existing empty dirs) on failure.
    ///
    /// # Errors
    /// Returns [`GitError`] if `out_dir` is non-empty, Git fails, or the materialized tree
    /// does not match `tree_sha`.
    pub fn checkout_tree_verified(
        &self,
        tree_sha: &GitOid,
        out_dir: &Path,
    ) -> Result<GitOid, GitError> {
        let created_by_us = prepare_empty_dir(out_dir)?;
        let mut rollback = OutDirRollbackGuard {
            out_dir,
            created_by_us,
            committed: false,
        };
        // Use std::path::absolute instead of fs::canonicalize so Windows never emits a
        // \\?\ verbatim prefix that breaks Git for Windows --work-tree resolution.
        let abs_out = std::path::absolute(out_dir).map_err(|source| GitError::Io {
            path: out_dir.to_path_buf(),
            source,
        })?;
        let out_str = path_to_str(&abs_out)?;

        // Keep temporary index files (and any .lock files) inside a private 0700 temp directory.
        let idx_dir = TempDirGuard::create("idx")?;
        let checkout_idx = idx_dir.path().join("checkout.idx");
        let checkout_idx_str = path_to_str(&checkout_idx)?;
        self.run_ok_stdout(
            &["read-tree", tree_sha.as_str()],
            &[("GIT_INDEX_FILE", checkout_idx_str)],
        )?;
        self.run_ok_stdout(
            &[
                "-c",
                "core.autocrlf=false",
                "--work-tree",
                out_str,
                "checkout-index",
                "-a",
                "-f",
            ],
            &[("GIT_INDEX_FILE", checkout_idx_str)],
        )?;

        let actual_raw =
            self.run_ok_stdout(&["write-tree"], &[("GIT_INDEX_FILE", checkout_idx_str)])?;
        let actual = parse_oid("write-tree", &actual_raw)?;
        if actual != *tree_sha {
            return Err(GitError::TreeMismatch {
                expected: tree_sha.clone(),
                actual,
            });
        }

        self.verify_checked_out_worktree(&abs_out, out_str, checkout_idx_str)?;

        drop(idx_dir);
        rollback.committed = true;
        Ok(actual)
    }

    fn verify_checked_out_worktree(
        &self,
        abs_out: &Path,
        out_str: &str,
        checkout_idx_str: &str,
    ) -> Result<(), GitError> {
        let index_env = [("GIT_INDEX_FILE", checkout_idx_str)];
        let (refresh_code, _, refresh_stderr) = self.run_raw_in_dir(
            Some(abs_out),
            &[
                "-c",
                "core.autocrlf=false",
                "--work-tree",
                out_str,
                "update-index",
                "-q",
                "--refresh",
            ],
            &index_env,
        )?;
        if refresh_code != 0 && refresh_code != 1 {
            return Err(GitError::CommandFailed {
                command: "update-index -q --refresh".to_string(),
                code: refresh_code,
                stderr: refresh_stderr,
            });
        }

        let (diff_code, _, diff_stderr) = self.run_raw_in_dir(
            Some(abs_out),
            &[
                "-c",
                "core.autocrlf=false",
                "--work-tree",
                out_str,
                "diff-files",
                "--exit-code",
                "--quiet",
            ],
            &index_env,
        )?;
        if diff_code == 1 {
            return Err(GitError::CheckoutVerificationFailed {
                detail: "materialized working tree has modified or missing tracked files"
                    .to_string(),
            });
        }
        if diff_code != 0 {
            return Err(GitError::CommandFailed {
                command: "diff-files --exit-code --quiet".to_string(),
                code: diff_code,
                stderr: diff_stderr,
            });
        }

        let (others_code, others_stdout, others_stderr) = self.run_raw_in_dir(
            Some(abs_out),
            &["--work-tree", out_str, "ls-files", "--others", "-z"],
            &index_env,
        )?;
        if others_code != 0 {
            return Err(GitError::CommandFailed {
                command: "ls-files --others -z".to_string(),
                code: others_code,
                stderr: others_stderr,
            });
        }
        let unexpected: Vec<String> = others_stdout
            .split(|&b| b == 0)
            .filter(|part| !part.is_empty())
            .map(|part| String::from_utf8_lossy(part).to_string())
            .collect();
        if !unexpected.is_empty() {
            return Err(GitError::CheckoutVerificationFailed {
                detail: format!(
                    "unexpected untracked files found in checkout directory: {}",
                    unexpected.join(", ")
                ),
            });
        }
        Ok(())
    }

    /// Pushes a single batch of branch refspecs to `remote` using explicit `--force-with-lease`
    /// expected OIDs derived strictly from `refs/remotes/<remote>/<branch>` (never falling back
    /// to `refs/heads/<branch>`, so un-fetched remote branches are never clobbered) and `--`
    /// before `remote`.
    ///
    /// # Errors
    /// Returns [`GitError`] if `git push` fails.
    pub fn push_branch_batch(
        &self,
        remote: &RemoteName,
        specs: &[(BranchName, GitOid)],
    ) -> Result<(), GitError> {
        let mut lease_args: Vec<String> = Vec::with_capacity(specs.len());
        let mut refspecs: Vec<String> = Vec::with_capacity(specs.len());

        for (branch, sha) in specs {
            let remote_tracking = format!("refs/remotes/{remote}/{branch}");
            let expected = self.try_rev_parse_ref(&remote_tracking);

            let lease = match expected {
                Some(oid) => format!("--force-with-lease=refs/heads/{branch}:{oid}"),
                None => format!("--force-with-lease=refs/heads/{branch}:"),
            };
            lease_args.push(lease);
            refspecs.push(format!("{sha}:refs/heads/{branch}"));
        }

        let mut args: Vec<&str> = Vec::with_capacity(lease_args.len() + refspecs.len() + 3);
        args.push("push");
        for lease in &lease_args {
            args.push(lease.as_str());
        }
        args.push("--");
        args.push(remote.as_str());
        for spec in &refspecs {
            args.push(spec.as_str());
        }

        let _ = self.run_ok_stdout(&args, &[])?;
        Ok(())
    }

    fn run_raw(
        &self,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> Result<(i32, Vec<u8>, String), GitError> {
        self.run_raw_in_dir(None, args, envs)
    }

    fn run_raw_in_dir(
        &self,
        cwd: Option<&Path>,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> Result<(i32, Vec<u8>, String), GitError> {
        let mut cmd = Command::new("git");
        cmd.env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        cmd.arg("--git-dir").arg(&self.git_dir);
        cmd.args(args);
        for &(key, val) in envs {
            cmd.env(key, val);
        }
        let output = cmd.output().map_err(|source| GitError::Spawn {
            command: args.join(" "),
            source,
        })?;
        let code = output.status.code().unwrap_or(-1);
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Ok((code, output.stdout, stderr))
    }

    fn run_merge_tree_raw(
        &self,
        merge_base: &GitOid,
        left: &GitOid,
        right: &GitOid,
    ) -> Result<(i32, Vec<u8>, String), GitError> {
        let mb_arg = format!("--merge-base={merge_base}");
        self.run_raw(
            &[
                "merge-tree",
                "--write-tree",
                "--name-only",
                "--no-messages",
                "-z",
                &mb_arg,
                left.as_str(),
                right.as_str(),
            ],
            &[],
        )
    }

    fn wrap_tree_as_commit(&self, oid: &GitOid) -> Result<Option<GitOid>, GitError> {
        let Ok(obj_type) = self.run_ok_stdout(&["cat-file", "-t", oid.as_str()], &[]) else {
            return Ok(None);
        };
        if obj_type != "tree" {
            return Ok(None);
        }
        let raw = self.run_ok_stdout(
            &[
                "commit-tree",
                oid.as_str(),
                "-m",
                "git-bucket merge operand",
            ],
            &DETERMINISTIC_COMMIT_ENV,
        )?;
        Ok(Some(parse_oid("commit-tree", &raw)?))
    }

    fn run_ok_stdout(&self, args: &[&str], envs: &[(&str, &str)]) -> Result<String, GitError> {
        let (code, stdout, stderr) = self.run_raw(args, envs)?;
        if code != 0 {
            return Err(GitError::CommandFailed {
                command: args.join(" "),
                code,
                stderr,
            });
        }
        let text = String::from_utf8(stdout).map_err(|_| GitError::InvalidUtf8 {
            command: args.join(" "),
        })?;
        Ok(text.trim().to_string())
    }
}

impl GitMerger for GitCli {
    type Error = GitError;

    fn resolve_tree(&self, oid: &GitOid) -> Result<GitOid, Self::Error> {
        let spec = format!("{oid}^{{tree}}");
        let raw = self.run_ok_stdout(&["rev-parse", "--verify", &spec], &[])?;
        parse_oid("rev-parse", &raw)
    }

    fn merge_base(&self, left: &GitOid, right: &GitOid) -> Result<GitOid, Self::Error> {
        let raw = self.run_ok_stdout(&["merge-base", left.as_str(), right.as_str()], &[])?;
        parse_oid("merge-base", &raw)
    }

    fn merge_tree(
        &self,
        merge_base: &GitOid,
        left: &GitOid,
        right: &GitOid,
    ) -> Result<MergeTreeOutcome, Self::Error> {
        let (code, stdout, stderr) = self.run_merge_tree_raw(merge_base, left, right)?;
        let first_empty = stdout
            .split(|&b| b == 0)
            .next()
            .is_none_or(|part| part.iter().all(u8::is_ascii_whitespace));
        if code != 0 && (code != 1 || first_empty) {
            let wrapped_mb = self.wrap_tree_as_commit(merge_base)?;
            let wrapped_left = self.wrap_tree_as_commit(left)?;
            let wrapped_right = self.wrap_tree_as_commit(right)?;
            if wrapped_mb.is_some() || wrapped_left.is_some() || wrapped_right.is_some() {
                let mb = wrapped_mb.as_ref().unwrap_or(merge_base);
                let l = wrapped_left.as_ref().unwrap_or(left);
                let r = wrapped_right.as_ref().unwrap_or(right);
                let (retry_code, retry_stdout, retry_stderr) = self.run_merge_tree_raw(mb, l, r)?;
                return parse_merge_tree_output(retry_code, &retry_stdout, retry_stderr);
            }
        }
        parse_merge_tree_output(code, &stdout, stderr)
    }

    fn commit_tree(
        &self,
        tree: &GitOid,
        parent: &GitOid,
        message: &str,
    ) -> Result<GitOid, Self::Error> {
        let raw = self.run_ok_stdout(
            &[
                "commit-tree",
                tree.as_str(),
                "-p",
                parent.as_str(),
                "-m",
                message,
            ],
            &DETERMINISTIC_COMMIT_ENV,
        )?;
        parse_oid("commit-tree", &raw)
    }

    fn diff_names(&self, base: &GitOid, head: &GitOid) -> Result<BTreeSet<String>, Self::Error> {
        let (code, stdout, stderr) = self.run_raw(
            &["diff", "--name-only", "-z", base.as_str(), head.as_str()],
            &[],
        )?;
        if code != 0 {
            return Err(GitError::CommandFailed {
                command: "diff --name-only".to_string(),
                code,
                stderr,
            });
        }
        let mut files = BTreeSet::new();
        for part in stdout.split(|&b| b == 0) {
            if !part.is_empty() {
                files.insert(String::from_utf8_lossy(part).to_string());
            }
        }
        Ok(files)
    }
}

impl TempDirGuard {
    /// Creates an isolated empty temporary directory atomically with `0700` mode on Unix,
    /// cleaned up automatically on drop.
    ///
    /// # Errors
    /// Returns [`GitError::Io`] if a unique directory cannot be created.
    pub fn create(tag: &str) -> Result<Self, GitError> {
        let mut last_err = None;
        for _ in 0..MAX_TEMP_CREATE_ATTEMPTS {
            let path = unique_temp_path(tag);
            match create_private_dir(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    last_err = Some((path, err));
                }
                Err(source) => return Err(GitError::Io { path, source }),
            }
        }
        let (path, source) = last_err.unwrap_or_else(|| {
            (
                unique_temp_path(tag),
                std::io::Error::new(ErrorKind::AlreadyExists, "exhausted temp directory retries"),
            )
        });
        Err(GitError::Io { path, source })
    }

    /// Returns the path of the temporary directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

impl Drop for OutDirRollbackGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            if self.created_by_us {
                let _ = fs::remove_dir_all(self.out_dir);
            } else {
                clean_dir_contents(self.out_dir);
            }
        }
    }
}

fn clean_dir_contents(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_dir = entry
            .file_type()
            .is_ok_and(|ft| ft.is_dir() && !ft.is_symlink());
        if is_dir {
            let _ = fs::remove_dir_all(&path);
        } else {
            let _ = fs::remove_file(&path);
        }
    }
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

fn unique_temp_path(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let pid = std::process::id();
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("git-bucket-{tag}-{pid}-{nanos}-{seq}"))
}

fn prepare_empty_dir(out_dir: &Path) -> Result<bool, GitError> {
    if out_dir.exists() {
        let mut entries = fs::read_dir(out_dir).map_err(|source| GitError::Io {
            path: out_dir.to_path_buf(),
            source,
        })?;
        if entries.next().is_some() {
            return Err(GitError::OutputDirNotEmpty {
                path: out_dir.to_path_buf(),
            });
        }
        Ok(false)
    } else {
        fs::create_dir_all(out_dir).map_err(|source| GitError::Io {
            path: out_dir.to_path_buf(),
            source,
        })?;
        Ok(true)
    }
}

fn path_to_str(path: &Path) -> Result<&str, GitError> {
    path.to_str()
        .ok_or_else(|| GitError::NonUtf8Path(path.to_path_buf()))
}

fn parse_merge_tree_output(
    code: i32,
    stdout: &[u8],
    stderr: String,
) -> Result<MergeTreeOutcome, GitError> {
    if code != 0 && code != 1 {
        return Err(GitError::CommandFailed {
            command: "merge-tree".to_string(),
            code,
            stderr,
        });
    }

    let mut parts = stdout.split(|&b| b == 0);
    let first = parts.next().unwrap_or_default();
    let tree_raw = String::from_utf8(first.to_vec()).map_err(|_| GitError::InvalidUtf8 {
        command: "merge-tree".to_string(),
    })?;
    let tree_trimmed = tree_raw.trim();
    if code == 1 && tree_trimmed.is_empty() {
        return Err(GitError::CommandFailed {
            command: "merge-tree".to_string(),
            code,
            stderr,
        });
    }
    let tree_sha = parse_oid("merge-tree", tree_trimmed)?;

    if code == 0 {
        return Ok(MergeTreeOutcome::Clean { tree_sha });
    }

    let mut file_set = BTreeSet::new();
    for part in parts {
        if part.is_empty() {
            break;
        }
        file_set.insert(String::from_utf8_lossy(part).to_string());
    }
    Ok(MergeTreeOutcome::Conflict {
        tree_sha,
        files: file_set.into_iter().collect(),
    })
}

fn parse_oid(command: &str, raw: &str) -> Result<GitOid, GitError> {
    GitOid::new(raw).map_err(|err| GitError::InvalidOid {
        command: command.to_string(),
        raw: raw.to_string(),
        detail: err.to_string(),
    })
}

/// Parses a forge-agnostic [`RepoId`] from HTTPS (including authenticated `https://user:token@...`),
/// SSH (`ssh://...` or `git@host:...`), or `git://` remote URLs without corrupting repo names
/// ending in `.`, `g`, `i`, or `t`.
#[must_use]
pub fn parse_repo_id_from_url(url: &str) -> Option<RepoId> {
    let trimmed = url.trim().trim_end_matches('/');
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);

    if let Some(after_scheme) = without_git
        .strip_prefix("https://")
        .or_else(|| without_git.strip_prefix("http://"))
        .or_else(|| without_git.strip_prefix("ssh://"))
        .or_else(|| without_git.strip_prefix("git://"))
    {
        let (_, path) = after_scheme.split_once('/')?;
        return RepoId::new(path).ok();
    }

    if let Some((left, path)) = without_git.split_once(':')
        && left.contains('@')
        && !left.contains('/')
    {
        let cleaned = path.strip_prefix('/').unwrap_or(path);
        return RepoId::new(cleaned).ok();
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_repo_id_handles_authenticated_https_nested_gitlab_and_dot_git_suffix() {
        assert_eq!(
            parse_repo_id_from_url("https://github.com/acme/audit.git")
                .as_ref()
                .map(RepoId::as_str),
            Some("acme/audit")
        );
        assert_eq!(
            parse_repo_id_from_url("https://github.com/acme/audit")
                .as_ref()
                .map(RepoId::as_str),
            Some("acme/audit")
        );
        assert_eq!(
            parse_repo_id_from_url("https://x-access-token:ghs_secret123@github.com/acme/app.git")
                .as_ref()
                .map(RepoId::as_str),
            Some("acme/app")
        );
        assert_eq!(
            parse_repo_id_from_url("https://gitlab.com/group/sub/project.git")
                .as_ref()
                .map(RepoId::as_str),
            Some("group/sub/project")
        );
        assert_eq!(
            parse_repo_id_from_url("git@gitlab.com:group/sub/project.git")
                .as_ref()
                .map(RepoId::as_str),
            Some("group/sub/project")
        );
        assert_eq!(
            parse_repo_id_from_url("ssh://git@gitea.example.com:2222/team/service.git")
                .as_ref()
                .map(RepoId::as_str),
            Some("team/service")
        );
        assert_eq!(parse_repo_id_from_url("/local/bare/repo.git"), None);
    }

    #[test]
    fn rollback_guard_cleans_preexisting_empty_dir_on_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDirGuard::create("rollback-test")?;
        {
            let _guard = OutDirRollbackGuard {
                out_dir: dir.path(),
                created_by_us: false,
                committed: false,
            };
            fs::write(dir.path().join("partial.txt"), "data")?;
            fs::create_dir_all(dir.path().join("nested/dir"))?;
            fs::write(dir.path().join("nested/dir/file.txt"), "nested")?;
        }
        assert!(dir.path().exists(), "pre-existing directory must remain");
        assert!(
            fs::read_dir(dir.path())?.next().is_none(),
            "written entries must be cleaned on rollback"
        );
        Ok(())
    }

    #[test]
    fn merge_tree_empty_stdout_exit_one_returns_command_failed() {
        let stderr = "error: object abc123 is a tree, not a commit".to_string();
        let err = parse_merge_tree_output(1, b"", stderr.clone());
        assert!(matches!(
            err,
            Err(GitError::CommandFailed {
                ref command,
                code: 1,
                stderr: ref actual_stderr,
            }) if command == "merge-tree" && actual_stderr == &stderr
        ));
    }

    fn run_git_test(dir: &Path, args: &[&str]) -> Result<(), Box<dyn std::error::Error>> {
        let output = Command::new("git")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .envs(DETERMINISTIC_COMMIT_ENV)
            .current_dir(dir)
            .args(args)
            .output()?;
        if !output.status.success() {
            return Err(format!(
                "git {} failed: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr)
            )
            .into());
        }
        Ok(())
    }

    #[test]
    fn wrap_tree_as_commit_matches_direct_tree_merge() -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDirGuard::create("wrap-tree-merge-test")?;
        let repo = dir.path();

        run_git_test(repo, &["init", "-b", "main"])?;
        fs::write(repo.join("shared.txt"), "base\n")?;
        run_git_test(repo, &["add", "."])?;
        run_git_test(repo, &["commit", "-m", "base"])?;

        let git = GitCli::open(repo)?;
        let base_commit = git.rev_parse_commit("HEAD")?;
        let base_tree = git.resolve_tree(&base_commit)?;

        // Branch A: modifies a.txt and shared.txt
        run_git_test(repo, &["checkout", "-b", "branch-a"])?;
        fs::write(repo.join("a.txt"), "from a\n")?;
        run_git_test(repo, &["add", "."])?;
        run_git_test(repo, &["commit", "-m", "add a"])?;
        let clean_left = git.rev_parse_commit("HEAD")?;

        fs::write(repo.join("shared.txt"), "left change\n")?;
        run_git_test(repo, &["add", "."])?;
        run_git_test(repo, &["commit", "-m", "conflict left"])?;
        let conflict_left = git.rev_parse_commit("HEAD")?;

        // Branch B: modifies b.txt and shared.txt
        run_git_test(repo, &["checkout", "-b", "branch-b", "main"])?;
        fs::write(repo.join("b.txt"), "from b\n")?;
        run_git_test(repo, &["add", "."])?;
        run_git_test(repo, &["commit", "-m", "add b"])?;
        let clean_right = git.rev_parse_commit("HEAD")?;

        fs::write(repo.join("shared.txt"), "right change\n")?;
        run_git_test(repo, &["add", "."])?;
        run_git_test(repo, &["commit", "-m", "conflict right"])?;
        let conflict_right = git.rev_parse_commit("HEAD")?;

        let wrapped_base = git
            .wrap_tree_as_commit(&base_tree)?
            .ok_or("expected tree OID to wrap as commit")?;
        assert!(
            git.wrap_tree_as_commit(&base_commit)?.is_none(),
            "commit OID must not be wrapped"
        );

        // Clean merge: wrapped base tree commit matches both base_commit and direct raw-tree merge_tree
        let (code, stdout, stderr) =
            git.run_merge_tree_raw(&wrapped_base, &clean_left, &clean_right)?;
        let wrapped_clean = parse_merge_tree_output(code, &stdout, stderr)?;
        let direct_clean = git.merge_tree(&base_tree, &clean_left, &clean_right)?;
        let (base_code, base_stdout, base_stderr) =
            git.run_merge_tree_raw(&base_commit, &clean_left, &clean_right)?;
        let commit_clean = parse_merge_tree_output(base_code, &base_stdout, base_stderr)?;
        assert_eq!(wrapped_clean, direct_clean);
        assert_eq!(wrapped_clean, commit_clean);
        assert!(matches!(wrapped_clean, MergeTreeOutcome::Clean { .. }));

        // Conflict merge: wrapped base tree commit matches both base_commit and direct raw-tree merge_tree
        let (code, stdout, stderr) =
            git.run_merge_tree_raw(&wrapped_base, &conflict_left, &conflict_right)?;
        let wrapped_conflict = parse_merge_tree_output(code, &stdout, stderr)?;
        let direct_conflict = git.merge_tree(&base_tree, &conflict_left, &conflict_right)?;
        let (base_code, base_stdout, base_stderr) =
            git.run_merge_tree_raw(&base_commit, &conflict_left, &conflict_right)?;
        let commit_conflict = parse_merge_tree_output(base_code, &base_stdout, base_stderr)?;
        assert_eq!(wrapped_conflict, direct_conflict);
        assert_eq!(wrapped_conflict, commit_conflict);
        assert!(matches!(
            wrapped_conflict,
            MergeTreeOutcome::Conflict { ref files, .. } if files == &["shared.txt"]
        ));

        Ok(())
    }
}
