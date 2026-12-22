use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use bucket_core::dag::DagError;
use bucket_core::fold::{
    self, BisectAction, BisectState, BisectVerdict, FoldError, GitMerger, ProbeOutcome,
};
use bucket_core::pins::{self, ManifestDiff, PinsError};
use bucket_core::token::{self, TokenError};
use bucket_core::types::{
    BranchName, BucketManifest, BucketToken, ConflictPartner, ConflictReport, FoldOutcome, GitOid,
    ManifestMember, MemberSpec, OrderProof, PinName, PinsFile, PrNumber, RemoteName, RepoId,
    SkippedDependent, StackEdge, ValidationError,
};
use clap::Args;
use serde::Serialize;
use squelch::{Squelch, SquelchArgs};
use thiserror::Error;

use crate::git::{GitCli, GitError, TempDirGuard};
use crate::push::{self, DEFAULT_MAX_BRANCHES_PER_PUSH, PushPlan};
use crate::ui;

/// Top-level CLI error type with actionable user-facing messages.
#[derive(Debug, Error)]
pub enum CliError {
    #[error(transparent)]
    Validation(#[from] ValidationError),

    #[error(transparent)]
    Dag(#[from] DagError),

    #[error(transparent)]
    Token(#[from] TokenError),

    #[error(transparent)]
    Pins(#[from] PinsError),

    #[error(transparent)]
    Git(#[from] GitError),

    #[error(transparent)]
    Fold(#[from] FoldError<GitError>),

    #[error("failed to read or write '{path}': {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },

    #[error("failed to execute check command '{command}': {source}")]
    CommandSpawn {
        command: String,
        #[source]
        source: std::io::Error,
    },

    #[error("{0}")]
    MissingCommits(String),

    #[error("JSON serialization failed: {0}")]
    Json(#[from] serde_json::Error),

    #[error("{0}")]
    Usage(String),

    #[error("check failed: {0}")]
    CheckFailed(String),

    #[error(
        "bucket is non-composable ({conflicts} conflict(s), {skipped} skipped dependent(s)); stack conflicting PRs/branches or pass --force to emit the clean subset"
    )]
    NonComposable { conflicts: usize, skipped: usize },
}

/// Arguments for `git-bucket create`.
#[derive(Debug, Args)]
pub struct CreateArgs {
    /// Repository identifier (`owner/repo` or `group/sub/repo`). Inferred from origin remote when omitted.
    #[arg(long)]
    pub repo: Option<RepoId>,

    /// Path to local Git repository or bare clone.
    #[arg(long, default_value = ".")]
    pub repo_dir: PathBuf,

    /// Base branch name used for mini-stack detection and default base SHA.
    #[arg(long, default_value = "main")]
    pub base: BranchName,

    /// Explicit 40-char base commit SHA (defaults to rev-parse of --base).
    #[arg(long)]
    pub base_sha: Option<GitOid>,

    /// Candidate local branches to fold (repeatable or comma-separated). Defaults to all local branches except --base.
    #[arg(long = "branches", value_delimiter = ',')]
    pub branches: Vec<BranchName>,

    /// Read candidate `MemberSpec` JSON array from a file instead of scanning local branches.
    #[arg(long, conflicts_with = "branches")]
    pub specs_json: Option<PathBuf>,

    /// Exclude draft members when reading from `--specs-json`.
    #[arg(long)]
    pub no_drafts: bool,

    /// Explicit mini-stack dependency as CHILD:PARENT branch names (repeatable).
    #[arg(long = "after", value_parser = parse_branch_after_edge)]
    pub after: Vec<StackEdge>,

    /// Allow emitting a partial bucket token even when conflicts make the full set non-composable.
    #[arg(long)]
    pub force: bool,
}

/// Arguments for `inspect` (`decode`).
#[derive(Debug, Args)]
pub struct InspectArgs {
    /// Bucket token (`gb1_...`).
    pub token: BucketToken,
}

/// Arguments for `git-bucket add`.
#[derive(Debug, Args)]
pub struct AddArgs {
    /// Existing bucket token (`gb1_...`).
    #[arg(long)]
    pub token: BucketToken,

    /// Branch name to add.
    #[arg(long)]
    pub branch: BranchName,

    /// 40-char head commit SHA (defaults to rev-parse of --branch).
    #[arg(long)]
    pub head: Option<GitOid>,

    /// Optional pull/merge request number metadata.
    #[arg(long)]
    pub pr: Option<PrNumber>,

    /// Parent branch name this branch depends on (repeatable).
    #[arg(long = "after")]
    pub after: Vec<BranchName>,

    /// Path to local Git repository or bare clone.
    #[arg(long, default_value = ".")]
    pub repo_dir: PathBuf,
}

/// Arguments for `git-bucket drop`.
#[derive(Debug, Args)]
pub struct DropArgs {
    /// Existing bucket token (`gb1_...`).
    #[arg(long)]
    pub token: BucketToken,

    /// Branch name to drop.
    #[arg(long)]
    pub branch: BranchName,

    /// Path to local Git repository or bare clone.
    #[arg(long, default_value = ".")]
    pub repo_dir: PathBuf,
}

/// Arguments for `checkout`.
#[derive(Debug, Args)]
pub struct CheckoutArgs {
    /// Bucket token (`gb1_...`).
    pub token: BucketToken,

    /// Empty or new output directory to populate.
    #[arg(long)]
    pub out: PathBuf,

    /// Path to local Git repository or bare clone.
    #[arg(long, default_value = ".")]
    pub repo_dir: PathBuf,
}

/// Arguments for `check`.
#[derive(Debug, Args)]
pub struct CheckArgs {
    /// Bucket token (`gb1_...`).
    pub token: BucketToken,

    /// Path to local Git repository or bare clone.
    #[arg(long, default_value = ".")]
    pub repo_dir: PathBuf,

    /// Shell command to execute inside an isolated checkout of the combined tree.
    #[arg(long)]
    pub cmd: Option<String>,

    /// Binary-search for the culprit or interacting pair with flake confirmation when --cmd fails.
    #[arg(long)]
    pub bisect: bool,
}

/// Arguments for `pin`.
#[derive(Debug, Args)]
pub struct PinArgs {
    /// Pin identifier (for example `staging` or `release-rc1`).
    pub name: PinName,

    /// Bucket token (`gb1_...`).
    pub token: BucketToken,

    /// Pin catalog file path.
    #[arg(long, default_value = "git-bucket.pins.json")]
    pub file: PathBuf,
}

/// Arguments for `pins`.
#[derive(Debug, Args)]
pub struct PinsArgs {
    /// Pin catalog file path.
    #[arg(long, default_value = "git-bucket.pins.json")]
    pub file: PathBuf,

    /// Diff two named pins (`--diff <from> <to>`).
    #[arg(long, num_args = 2, value_names = ["FROM", "TO"])]
    pub diff: Option<Vec<PinName>>,
}

/// Arguments for `push`.
#[derive(Debug, Args)]
pub struct PushArgs {
    /// Bucket token (`gb1_...`).
    pub token: BucketToken,

    /// Validated Git remote name.
    #[arg(long, default_value = "origin")]
    pub remote: RemoteName,

    /// Path to local Git repository or bare clone.
    #[arg(long, default_value = ".")]
    pub repo_dir: PathBuf,

    /// Maximum branches per `git push` batch (default 3 obeys GitHub's webhook limit).
    #[arg(long, default_value_t = DEFAULT_MAX_BRANCHES_PER_PUSH)]
    pub max_batch: usize,

    /// Print the batched push plan without pushing (default).
    #[arg(long, conflicts_with = "apply")]
    pub dry_run: bool,

    /// Execute the batched `git push --force-with-lease` commands.
    #[arg(long)]
    pub apply: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct StackSuggestion {
    pub(crate) member: BranchName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pr: Option<PrNumber>,
    pub(crate) partner: ConflictPartner,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) partner_pr: Option<PrNumber>,
    pub(crate) files: Vec<String>,
    pub(crate) suggested_command: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct CreateOutput {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) repo: Option<RepoId>,
    pub(crate) base_branch: BranchName,
    pub(crate) base_sha: GitOid,
    pub(crate) composable: bool,
    pub(crate) forced: bool,
    pub(crate) candidate_members: usize,
    pub(crate) clean_members: usize,
    pub(crate) conflict_count: usize,
    pub(crate) skipped_dependents_count: usize,
    pub(crate) tree_sha: GitOid,
    pub(crate) commit_sha: GitOid,
    pub(crate) elapsed_ms: f64,
    pub(crate) token_len: usize,
    pub(crate) token: BucketToken,
    pub(crate) order_proof: OrderProof,
    pub(crate) manifest: BucketManifest,
    pub(crate) all_detected_edges: Vec<StackEdge>,
    pub(crate) conflicts: Vec<ConflictReport>,
    pub(crate) skipped_dependents: Vec<SkippedDependent>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) stack_suggestions: Vec<StackSuggestion>,
}

#[derive(Debug, Serialize)]
pub(crate) struct InspectOutput {
    pub(crate) token_len: usize,
    pub(crate) manifest: BucketManifest,
}

#[derive(Debug, Serialize)]
pub(crate) struct MutationOutput {
    pub(crate) action: &'static str,
    pub(crate) branch: BranchName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pr: Option<PrNumber>,
    pub(crate) cascade_dropped: Vec<BranchName>,
    pub(crate) member_count: usize,
    pub(crate) tree_sha: GitOid,
    pub(crate) commit_sha: GitOid,
    pub(crate) elapsed_ms: f64,
    pub(crate) token_len: usize,
    pub(crate) token: BucketToken,
    pub(crate) manifest: BucketManifest,
}

#[derive(Debug, Serialize)]
pub(crate) struct CheckoutOutput {
    pub(crate) out_dir: PathBuf,
    pub(crate) expected_tree_sha: GitOid,
    pub(crate) disk_tree_sha: GitOid,
    pub(crate) verified: bool,
    pub(crate) elapsed_ms: f64,
}

#[derive(Debug, Serialize)]
pub(crate) struct BisectStepTrace {
    pub(crate) step: usize,
    pub(crate) reason: &'static str,
    pub(crate) prefix: Vec<BranchName>,
    pub(crate) outcome: ProbeOutcome,
    pub(crate) elapsed_ms: f64,
}

#[derive(Debug, Serialize)]
pub(crate) struct CommandRunOutput {
    pub(crate) command: String,
    pub(crate) passed: bool,
    pub(crate) exit_code: i32,
    pub(crate) elapsed_ms: f64,
}

#[derive(Debug, Serialize)]
pub(crate) struct CheckOutput {
    pub(crate) token_tree_sha: GitOid,
    pub(crate) tree_matches_token: bool,
    pub(crate) order_proof: OrderProof,
    pub(crate) command_run: Option<CommandRunOutput>,
    pub(crate) bisect_steps: Vec<BisectStepTrace>,
    pub(crate) bisect_verdict: Option<BisectVerdict>,
}

#[derive(Debug, Serialize)]
pub(crate) struct PinOutput {
    pub(crate) file: PathBuf,
    pub(crate) name: PinName,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) repo: Option<RepoId>,
    pub(crate) tree_sha: GitOid,
    pub(crate) member_count: usize,
    pub(crate) token: BucketToken,
}

#[derive(Debug, Serialize)]
pub(crate) struct PinsDiffOutput {
    pub(crate) from: PinName,
    pub(crate) to: PinName,
    pub(crate) diff: ManifestDiff,
}

/// Parses a `CHILD:PARENT` branch dependency edge.
///
/// # Errors
/// Returns an error string if the input is not `CHILD:PARENT` of valid branch names.
pub fn parse_branch_after_edge(raw: &str) -> Result<StackEdge, String> {
    let Some((child, parent)) = raw.split_once(':') else {
        return Err(format!(
            "invalid --after edge '{raw}': expected CHILD:PARENT (for example feat/b:feat/a)"
        ));
    };
    let member = child.parse::<BranchName>().map_err(|e| e.to_string())?;
    let after = parent.parse::<BranchName>().map_err(|e| e.to_string())?;
    Ok(StackEdge { after, member })
}

/// Executes pure-Git `git-bucket create`.
///
/// # Errors
/// Returns [`CliError`] if the repo, inputs, or folding fail.
pub fn run_create(args: &CreateArgs, squelch: &SquelchArgs) -> Result<(), CliError> {
    let git = GitCli::open(&args.repo_dir)?;
    let repo = args.repo.clone().or_else(|| git.infer_repo_id());
    let base_sha = match &args.base_sha {
        Some(oid) => oid.clone(),
        None => git.rev_parse_commit(args.base.as_str())?,
    };

    let mut specs = if let Some(path) = &args.specs_json {
        let raw = fs::read_to_string(path).map_err(|source| CliError::Io {
            path: path.clone(),
            source,
        })?;
        serde_json::from_str::<Vec<MemberSpec>>(&raw)?
    } else if !args.branches.is_empty() {
        let mut out = Vec::with_capacity(args.branches.len());
        for branch in &args.branches {
            let head_sha = git.rev_parse_commit(branch.as_str())?;
            out.push(MemberSpec {
                branch: branch.clone(),
                head_sha,
                base_branch: Some(args.base.clone()),
                pr: None,
                title: None,
                is_draft: false,
            });
        }
        out
    } else {
        git.list_local_branches()?
            .into_iter()
            .filter(|(branch, _)| branch != &args.base)
            .map(|(branch, head_sha)| MemberSpec {
                branch,
                head_sha,
                base_branch: Some(args.base.clone()),
                pr: None,
                title: None,
                is_draft: false,
            })
            .collect()
    };

    if args.no_drafts {
        specs.retain(|spec| !spec.is_draft);
    }

    run_create_with_specs(
        &git,
        repo,
        args.base.clone(),
        base_sha,
        &specs,
        &args.after,
        args.force,
        squelch,
    )
}

/// Shared fold + report runner used by both `git-bucket create` and `gh-bucket create`.
///
/// Fails closed with [`CliError::NonComposable`] when conflicts exist unless `force` is true.
///
/// # Errors
/// Returns [`CliError`] if folding, encoding, serialization, or composability check fails.
#[allow(clippy::too_many_arguments)]
pub fn run_create_with_specs(
    git: &GitCli,
    repo: Option<RepoId>,
    base_branch: BranchName,
    base_sha: GitOid,
    specs: &[MemberSpec],
    extra_edges: &[StackEdge],
    force: bool,
    squelch: &SquelchArgs,
) -> Result<(), CliError> {
    verify_commits_present(git, &base_branch, &base_sha, specs)?;

    let candidate_members = specs.len();
    let started = Instant::now();
    let outcome: FoldOutcome =
        fold::fold_bucket(git, repo, &base_branch, &base_sha, specs, extra_edges)?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let token = token::encode_token(&outcome.manifest)?;

    let stack_suggestions = build_stack_suggestions(&outcome.conflicts, &outcome.manifest);
    let composable = outcome.conflicts.is_empty();
    let report = CreateOutput {
        repo: outcome.manifest.repo().cloned(),
        base_branch,
        base_sha,
        composable,
        forced: force && !composable,
        candidate_members,
        clean_members: outcome.manifest.members().len(),
        conflict_count: outcome.conflicts.len(),
        skipped_dependents_count: outcome.skipped_dependents.len(),
        tree_sha: outcome.manifest.tree_sha().clone(),
        commit_sha: outcome.commit_sha,
        elapsed_ms,
        token_len: token.len(),
        token,
        order_proof: outcome.order_proof,
        manifest: outcome.manifest,
        all_detected_edges: outcome.all_detected_edges,
        conflicts: outcome.conflicts,
        skipped_dependents: outcome.skipped_dependents,
        stack_suggestions,
    };

    emit_output(squelch, &report, ui::format_create_human)?;

    if !composable && !force {
        return Err(CliError::NonComposable {
            conflicts: report.conflict_count,
            skipped: report.skipped_dependents_count,
        });
    }
    Ok(())
}

/// Decodes and prints a bucket token.
///
/// # Errors
/// Returns [`CliError`] if decoding or output formatting fails.
pub fn run_inspect(args: &InspectArgs, squelch: &SquelchArgs) -> Result<(), CliError> {
    let manifest = token::decode_token(&args.token)?;
    let out = InspectOutput {
        token_len: args.token.len(),
        manifest,
    };
    emit_output(squelch, &out, ui::format_inspect_human)
}

/// Adds a branch member to an existing bucket token and refolds.
///
/// # Errors
/// Returns [`CliError`] if decoding, ref resolution, or refolding fails.
pub fn run_add(args: &AddArgs, squelch: &SquelchArgs) -> Result<(), CliError> {
    let manifest = token::decode_token(&args.token)?;
    let git = GitCli::open(&args.repo_dir)?;
    let head_sha = match &args.head {
        Some(oid) => oid.clone(),
        None => git.rev_parse_commit(args.branch.as_str())?,
    };
    let member = ManifestMember {
        branch: args.branch.clone(),
        head_sha,
        pr: args.pr,
    };

    run_add_member(&git, &manifest, member, &args.after, squelch)
}

/// Shared add-member runner used by both `git-bucket add` and `gh-bucket add`.
///
/// # Errors
/// Returns [`CliError`] if refolding or encoding fails.
pub fn run_add_member(
    git: &GitCli,
    manifest: &BucketManifest,
    member: ManifestMember,
    after: &[BranchName],
    squelch: &SquelchArgs,
) -> Result<(), CliError> {
    verify_member_commit_present(git, &member.branch, member.pr, &member.head_sha)?;

    let branch = member.branch.clone();
    let pr = member.pr;
    let started = Instant::now();
    let (updated, commit_sha) = fold::add_member_and_refold(git, manifest, member, after)?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let new_token = token::encode_token(&updated)?;

    let out = MutationOutput {
        action: "add",
        branch,
        pr,
        cascade_dropped: Vec::new(),
        member_count: updated.members().len(),
        tree_sha: updated.tree_sha().clone(),
        commit_sha,
        elapsed_ms,
        token_len: new_token.len(),
        token: new_token,
        manifest: updated,
    };
    emit_output(squelch, &out, ui::format_mutation_human)
}

/// Drops a branch (and stacked dependents) from a bucket token with zero rebases.
///
/// # Errors
/// Returns [`CliError`] if decoding, lookup, or refolding fails.
pub fn run_drop(args: &DropArgs, squelch: &SquelchArgs) -> Result<(), CliError> {
    run_drop_branch(&args.token, &args.branch, &args.repo_dir, squelch)
}

/// Shared drop runner accepting a resolved [`BranchName`].
///
/// # Errors
/// Returns [`CliError`] if decoding, lookup, or refolding fails.
pub fn run_drop_branch(
    token: &BucketToken,
    branch: &BranchName,
    repo_dir: &Path,
    squelch: &SquelchArgs,
) -> Result<(), CliError> {
    let manifest = token::decode_token(token)?;
    let dropped_pr = manifest.find_member(branch).and_then(|m| m.pr);
    let git = GitCli::open(repo_dir)?;
    verify_manifest_commits_present(&git, &manifest)?;

    let started = Instant::now();
    let (updated, cascade_dropped, commit_sha) =
        fold::drop_member_and_refold(&git, &manifest, branch)?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let new_token = token::encode_token(&updated)?;

    let out = MutationOutput {
        action: "drop",
        branch: branch.clone(),
        pr: dropped_pr,
        cascade_dropped,
        member_count: updated.members().len(),
        tree_sha: updated.tree_sha().clone(),
        commit_sha,
        elapsed_ms,
        token_len: new_token.len(),
        token: new_token,
        manifest: updated,
    };
    emit_output(squelch, &out, ui::format_mutation_human)
}

/// Reconstructs the tree from ONLY the token (zero orphan commits!) and materializes it into `--out`.
///
/// # Errors
/// Returns [`CliError`] if refolding, tree verification, or checkout fails.
pub fn run_checkout(args: &CheckoutArgs, squelch: &SquelchArgs) -> Result<(), CliError> {
    let manifest = token::decode_token(&args.token)?;
    let git = GitCli::open(&args.repo_dir)?;
    verify_manifest_commits_present(&git, &manifest)?;
    let started = Instant::now();

    // Tree-only refold writes zero orphan commit objects to .git/objects.
    let refolded_tree = fold::refold_tree(&git, &manifest)?;
    if refolded_tree != *manifest.tree_sha() {
        return Err(CliError::Git(GitError::TreeMismatch {
            expected: manifest.tree_sha().clone(),
            actual: refolded_tree,
        }));
    }

    let disk_tree_sha = git.checkout_tree_verified(manifest.tree_sha(), &args.out)?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let out = CheckoutOutput {
        out_dir: args.out.clone(),
        expected_tree_sha: manifest.tree_sha().clone(),
        verified: disk_tree_sha == *manifest.tree_sha(),
        disk_tree_sha,
        elapsed_ms,
    };

    emit_output(squelch, &out, ui::format_checkout_human)
}

/// Verifies order independence, optionally runs `--cmd` in an isolated checkout,
/// and optionally bisects failures down to a single culprit or interacting pair.
///
/// ALWAYS exits non-zero when order-independence fails or `--cmd` fails (even after `--bisect`).
///
/// # Errors
/// Returns [`CliError`] if verification, execution, or the test command fails.
pub fn run_check(args: &CheckArgs, squelch: &SquelchArgs) -> Result<(), CliError> {
    if args.bisect && args.cmd.is_none() {
        return Err(CliError::Usage(
            "--bisect requires --cmd <shell_cmd>".to_string(),
        ));
    }

    let manifest = token::decode_token(&args.token)?;
    let git = GitCli::open(&args.repo_dir)?;
    verify_manifest_commits_present(&git, &manifest)?;
    let order_proof = fold::verify_order_independence(&git, &manifest)?;
    let tree_matches_token =
        order_proof.identical && order_proof.forward_tree_sha == *manifest.tree_sha();

    let mut command_run: Option<CommandRunOutput> = None;
    let mut bisect_steps: Vec<BisectStepTrace> = Vec::new();
    let mut bisect_verdict: Option<BisectVerdict> = None;

    if let Some(shell_cmd) = args.cmd.as_deref() {
        let run = run_cmd_in_tree(&git, &order_proof.forward_tree_sha, shell_cmd)?;
        let passed = run.passed;
        command_run = Some(run);

        if !passed && args.bisect {
            let (steps, verdict) =
                run_bisection(&git, &manifest, &order_proof.forward_order, shell_cmd)?;
            bisect_steps = steps;
            bisect_verdict = Some(verdict);
        }
    }

    let out = CheckOutput {
        token_tree_sha: manifest.tree_sha().clone(),
        tree_matches_token,
        order_proof,
        command_run,
        bisect_steps,
        bisect_verdict,
    };

    emit_output(squelch, &out, ui::format_check_human)?;

    if !out.tree_matches_token {
        return Err(CliError::CheckFailed(
            "order-independence or token tree verification failed".to_string(),
        ));
    }
    if let Some(ref run) = out.command_run
        && !run.passed
    {
        return Err(CliError::CheckFailed(format!(
            "command exited with status {}",
            run.exit_code
        )));
    }
    Ok(())
}

/// Saves a named bucket token into a pins catalog file.
///
/// # Errors
/// Returns [`CliError`] if decoding or file I/O fails.
pub fn run_pin(args: &PinArgs, squelch: &SquelchArgs) -> Result<(), CliError> {
    let manifest = token::decode_token(&args.token)?;
    let mut pins_file = load_pins_or_default(&args.file)?;
    pins::upsert_pin(
        &mut pins_file,
        args.name.clone(),
        args.token.clone(),
        &manifest,
    );
    let formatted = pins::format_pins(&pins_file)?;
    fs::write(&args.file, formatted).map_err(|source| CliError::Io {
        path: args.file.clone(),
        source,
    })?;

    let out = PinOutput {
        file: args.file.clone(),
        name: args.name.clone(),
        repo: manifest.repo().cloned(),
        tree_sha: manifest.tree_sha().clone(),
        member_count: manifest.members().len(),
        token: args.token.clone(),
    };
    emit_output(squelch, &out, ui::format_pin_human)
}

/// Lists saved pins or diffs two named pins.
///
/// # Errors
/// Returns [`CliError`] if reading, parsing, or lookup fails.
pub fn run_pins(args: &PinsArgs, squelch: &SquelchArgs) -> Result<(), CliError> {
    let diff_pair = match &args.diff {
        Some(pair) => match (pair.first(), pair.get(1)) {
            (Some(from), Some(to)) => Some((from.clone(), to.clone())),
            _ => return Err(CliError::Usage("--diff requires two pin names".to_string())),
        },
        None => None,
    };

    let pins_file = load_pins_or_default(&args.file)?;
    if let Some((from, to)) = diff_pair {
        let Some(left) = pins_file.pins.get(&from) else {
            return Err(CliError::Usage(format!("pin '{from}' not found")));
        };
        let Some(right) = pins_file.pins.get(&to) else {
            return Err(CliError::Usage(format!("pin '{to}' not found")));
        };
        let old_manifest = token::decode_token(&left.token)?;
        let new_manifest = token::decode_token(&right.token)?;
        let diff = pins::diff_manifests(&old_manifest, &new_manifest);
        let out = PinsDiffOutput { from, to, diff };
        return emit_output(squelch, &out, ui::format_pins_diff_human);
    }

    let file_display = args.file.display().to_string();
    emit_output(squelch, &pins_file, |pf| {
        ui::format_pins_list_human(pf, &file_display)
    })
}

/// Plans (or applies with `--apply`) batched `git push --force-with-lease` commands.
///
/// # Errors
/// Returns [`CliError`] if decoding, planning, or pushing fails.
pub fn run_push(args: &PushArgs, squelch: &SquelchArgs) -> Result<(), CliError> {
    let manifest = token::decode_token(&args.token)?;
    let plan: PushPlan = push::plan_push(&manifest, &args.remote, args.max_batch, !args.apply)?;

    if args.apply {
        let git = GitCli::open(&args.repo_dir)?;
        for batch in &plan.batches {
            let specs: Vec<(BranchName, GitOid)> = batch
                .branches
                .iter()
                .map(|b| (b.branch.clone(), b.head_sha.clone()))
                .collect();
            git.push_branch_batch(&plan.remote, &specs)?;
        }
    }

    emit_output(squelch, &plan, ui::format_push_human)
}

/// Emits any output payload through `squelch` (human text on TTY, TOON when piped, JSON with `--json`).
///
/// # Errors
/// Returns [`CliError::Usage`] if formatting fails.
pub fn emit_output<T: Serialize>(
    squelch: &SquelchArgs,
    value: &T,
    human: impl FnOnce(&T) -> String,
) -> Result<(), CliError> {
    let rendered = Squelch::new(squelch)
        .render_to_string(value, human)
        .map_err(|err| CliError::Usage(err.to_string()))?;
    println!("{rendered}");
    Ok(())
}

fn build_stack_suggestions(
    conflicts: &[ConflictReport],
    manifest: &BucketManifest,
) -> Vec<StackSuggestion> {
    let mut out = Vec::new();
    for conflict in conflicts {
        for attr in &conflict.attributions {
            let (partner_pr, suggested_command) = match &attr.partner {
                ConflictPartner::Member(partner_branch) => {
                    let partner_pr = manifest.find_member(partner_branch).and_then(|m| m.pr);
                    let cmd = match (partner_pr, conflict.pr) {
                        (Some(p_pr), Some(c_pr)) => format!("gh stack link {p_pr} {c_pr}"),
                        _ => format!(
                            "git bucket create --after {}:{}",
                            conflict.branch, partner_branch
                        ),
                    };
                    (partner_pr, cmd)
                }
                ConflictPartner::Base(base) => {
                    (None, format!("git rebase {base} {}", conflict.branch))
                }
                ConflictPartner::MultiWay(branches) => (
                    None,
                    format!(
                        "stack {} onto [{}]",
                        conflict.branch,
                        ui::format_branch_list(branches)
                    ),
                ),
            };
            out.push(StackSuggestion {
                member: conflict.branch.clone(),
                pr: conflict.pr,
                partner: attr.partner.clone(),
                partner_pr,
                files: attr.files.clone(),
                suggested_command,
            });
        }
    }
    out
}

fn run_cmd_in_tree(
    git: &GitCli,
    tree_sha: &GitOid,
    shell_cmd: &str,
) -> Result<CommandRunOutput, CliError> {
    let temp = TempDirGuard::create("check")?;
    let _ = git.checkout_tree_verified(tree_sha, temp.path())?;
    let started = Instant::now();
    #[cfg(windows)]
    let mut cmd = {
        let mut command = Command::new("cmd");
        command.arg("/C").arg(shell_cmd);
        command
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut command = Command::new("sh");
        command.arg("-c").arg(shell_cmd);
        command
    };
    let status =
        cmd.current_dir(temp.path())
            .status()
            .map_err(|source| CliError::CommandSpawn {
                command: shell_cmd.to_string(),
                source,
            })?;
    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
    let exit_code = status.code().unwrap_or(-1);
    Ok(CommandRunOutput {
        command: shell_cmd.to_string(),
        passed: status.success(),
        exit_code,
        elapsed_ms,
    })
}

fn verify_commits_present(
    git: &GitCli,
    base_branch: &BranchName,
    base_sha: &GitOid,
    specs: &[MemberSpec],
) -> Result<(), CliError> {
    let mut missing = Vec::new();
    if !git.commit_exists(base_sha)? {
        missing.push(format!(
            "  - base branch '{base_branch}' ({base_sha}): git fetch origin {base_branch}"
        ));
    }
    for spec in specs {
        if !git.commit_exists(&spec.head_sha)? {
            missing.push(format_missing_commit_hint(
                &spec.branch,
                spec.pr,
                &spec.head_sha,
            ));
        }
    }
    if !missing.is_empty() {
        return Err(CliError::MissingCommits(format!(
            "missing local Git commit object(s) required for folding:\n{}",
            missing.join("\n")
        )));
    }
    Ok(())
}

fn verify_manifest_commits_present(
    git: &GitCli,
    manifest: &BucketManifest,
) -> Result<(), CliError> {
    let mut missing = Vec::new();
    if !git.commit_exists(manifest.base_sha())? {
        missing.push(format!(
            "  - base commit {}: git fetch origin {}",
            manifest.base_sha(),
            manifest.base_sha()
        ));
    }
    for member in manifest.members() {
        if !git.commit_exists(&member.head_sha)? {
            missing.push(format_missing_commit_hint(
                &member.branch,
                member.pr,
                &member.head_sha,
            ));
        }
    }
    if !missing.is_empty() {
        return Err(CliError::MissingCommits(format!(
            "missing local Git commit object(s) required to reconstruct token:\n{}",
            missing.join("\n")
        )));
    }
    Ok(())
}

fn verify_member_commit_present(
    git: &GitCli,
    branch: &BranchName,
    pr: Option<PrNumber>,
    head_sha: &GitOid,
) -> Result<(), CliError> {
    if !git.commit_exists(head_sha)? {
        let hint = format_missing_commit_hint(branch, pr, head_sha);
        return Err(CliError::MissingCommits(format!(
            "missing local Git commit object required for folding:\n{hint}"
        )));
    }
    Ok(())
}

fn format_missing_commit_hint(
    branch: &BranchName,
    pr: Option<PrNumber>,
    head_sha: &GitOid,
) -> String {
    match pr {
        Some(num) => {
            format!("  - PR #{num} ({branch}) {head_sha}: git fetch origin refs/pull/{num}/head")
        }
        None => format!("  - branch '{branch}' ({head_sha}): git fetch origin {branch}"),
    }
}

fn run_bisection(
    git: &GitCli,
    manifest: &BucketManifest,
    ordered: &[BranchName],
    shell_cmd: &str,
) -> Result<(Vec<BisectStepTrace>, BisectVerdict), CliError> {
    let mut state = BisectState::new(ordered.to_vec(), manifest.edges().to_vec());
    let mut action = state.next_action();
    let mut traces = Vec::new();
    let mut step = 0usize;

    let verdict = loop {
        match action {
            BisectAction::TestPrefix { prefix, reason } => {
                step += 1;
                let tree_sha = if prefix.is_empty() {
                    git.resolve_tree(manifest.base_sha())?
                } else {
                    fold::refold_prefix_tree(git, manifest, &prefix)?
                };
                let run = run_cmd_in_tree(git, &tree_sha, shell_cmd)?;
                let outcome = if run.passed {
                    ProbeOutcome::Pass
                } else {
                    ProbeOutcome::Fail
                };
                traces.push(BisectStepTrace {
                    step,
                    reason,
                    prefix,
                    outcome,
                    elapsed_ms: run.elapsed_ms,
                });
                action = fold::bisect_step(&mut state, outcome);
            }
            BisectAction::Finished(verdict) => break verdict,
        }
    };

    Ok((traces, verdict))
}

fn load_pins_or_default(path: &Path) -> Result<PinsFile, CliError> {
    if !path.exists() {
        return Ok(PinsFile::default());
    }
    let raw = fs::read_to_string(path).map_err(|source| CliError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(pins::parse_pins(&raw)?)
}
