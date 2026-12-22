use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::dag::{self, DagError, TopoStrategy};
use crate::types::{
    BranchName, BucketManifest, CollisionAttribution, ConflictPartner, ConflictReport, FoldOutcome,
    GitOid, ManifestMember, MemberSpec, OrderProof, RepoId, SkippedDependent, StackEdge,
    ValidationError,
};

/// Result of a single three-way `git merge-tree --write-tree` operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MergeTreeOutcome {
    Clean {
        tree_sha: GitOid,
    },
    Conflict {
        tree_sha: GitOid,
        files: Vec<String>,
    },
}

/// Narrow Sans-I/O Git plumbing boundary required for folding, attribution, and refolding.
pub trait GitMerger {
    type Error: Error + Send + Sync + 'static;

    /// Resolves a commit or tree object ID to its tree object ID.
    ///
    /// # Errors
    /// Returns `Self::Error` if the object cannot be resolved.
    fn resolve_tree(&self, oid: &GitOid) -> Result<GitOid, Self::Error>;

    /// Computes the merge-base commit between `left` and `right`.
    ///
    /// # Errors
    /// Returns `Self::Error` if no common ancestor can be found.
    fn merge_base(&self, left: &GitOid, right: &GitOid) -> Result<GitOid, Self::Error>;

    /// Performs a pure in-object-store three-way merge using an explicit merge-base.
    ///
    /// # Errors
    /// Returns `Self::Error` if Git fails to execute the merge.
    fn merge_tree(
        &self,
        merge_base: &GitOid,
        left: &GitOid,
        right: &GitOid,
    ) -> Result<MergeTreeOutcome, Self::Error>;

    /// Creates a commit object pointing to `tree` with a single `parent`.
    ///
    /// # Errors
    /// Returns `Self::Error` if Git fails to write the commit object.
    fn commit_tree(
        &self,
        tree: &GitOid,
        parent: &GitOid,
        message: &str,
    ) -> Result<GitOid, Self::Error>;

    /// Lists file paths modified between `base` and `head`.
    ///
    /// # Errors
    /// Returns `Self::Error` if Git fails to diff the two revisions.
    fn diff_names(&self, base: &GitOid, head: &GitOid) -> Result<BTreeSet<String>, Self::Error>;
}

/// Errors produced during folding, refolding, or manifest mutation.
#[derive(Debug, Error)]
pub enum FoldError<E: Error + Send + Sync + 'static> {
    #[error(transparent)]
    Dag(#[from] DagError),

    #[error(transparent)]
    Validation(#[from] ValidationError),

    #[error("git error: {0}")]
    Git(E),

    #[error("branch '{0}' is not present in this bucket")]
    MemberNotFound(BranchName),

    #[error("branch '{0}' is already present in this bucket")]
    MemberAlreadyExists(BranchName),

    #[error("prefix is not dependency-closed: '{member}' requires '{missing_dependency}'")]
    PrefixNotClosed {
        member: BranchName,
        missing_dependency: BranchName,
    },

    #[error("refold conflict on branch '{branch}' in files: {}", .files.join(", "))]
    RefoldConflict {
        branch: BranchName,
        files: Vec<String>,
    },
}

/// Outcome of running a test command on a bisection subset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeOutcome {
    Pass,
    Fail,
}

/// Final verdict of binary-search bisection with solo isolation, interacting-pair detection,
/// and flake confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum BisectVerdict {
    Culprit {
        member: BranchName,
        index: usize,
        runs: usize,
    },
    InteractingPair {
        member_a: BranchName,
        member_b: BranchName,
        runs: usize,
    },
    BaseAlreadyFails {
        runs: usize,
    },
    Flaky {
        detail: String,
        runs: usize,
    },
    Empty,
}

/// Next instruction emitted by the pure bisection state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BisectAction {
    TestPrefix {
        prefix: Vec<BranchName>,
        reason: &'static str,
    },
    Finished(BisectVerdict),
}

/// Pure Sans-I/O state machine for binary-search culprit and interacting-pair bisection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BisectState {
    ordered: Vec<BranchName>,
    edges: Vec<StackEdge>,
    low: usize,
    high: usize,
    base_verified_good: bool,
    runs: usize,
    phase: BisectPhase,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BisectPhase {
    Search {
        mid: usize,
    },
    VerifyBase,
    ProbeSolo {
        culprit_idx: usize,
        solo: Vec<BranchName>,
    },
    ConfirmPrefixFail {
        culprit_idx: usize,
        solo: Vec<BranchName>,
    },
    SearchPartner {
        culprit_idx: usize,
        solo: Vec<BranchName>,
        partner_low: usize,
        partner_high: usize,
        mid: usize,
    },
    Done(BisectVerdict),
}

struct FoldCache {
    merge_bases: BTreeMap<BranchName, GitOid>,
    touched_files: BTreeMap<BranchName, BTreeSet<String>>,
}

struct TreeFoldPass {
    tree_sha: GitOid,
    conflict: Option<(BranchName, Vec<String>)>,
}

struct FoldInputs<'a> {
    all_edges: Vec<StackEdge>,
    specs_by_branch: BTreeMap<BranchName, &'a MemberSpec>,
    members_by_branch: BTreeMap<BranchName, ManifestMember>,
    order: Vec<BranchName>,
    parent_map: BTreeMap<BranchName, BranchName>,
}

struct FoldContext<'a, M: GitMerger> {
    merger: &'a M,
    base_sha: &'a GitOid,
    members: &'a BTreeMap<BranchName, ManifestMember>,
    parent_map: &'a BTreeMap<BranchName, BranchName>,
    cache: FoldCache,
}

struct ConflictCandidates {
    primary: Vec<BranchName>,
    fallback: Vec<BranchName>,
}

struct ConflictTarget<'a> {
    branch: &'a BranchName,
    head_sha: GitOid,
    merge_base: GitOid,
    ancestors: Vec<BranchName>,
    all_edges: &'a [StackEdge],
}

#[derive(Default)]
struct AttributionAcc {
    attributions: Vec<CollisionAttribution>,
    covered: BTreeSet<String>,
}

/// Folds candidate branches/PRs onto `base_sha`, attributes conflicts to root partners,
/// computes the canonical `ForwardMinBranch` tree, and verifies forward/reverse order independence.
///
/// # Errors
/// Returns [`FoldError`] if the dependency graph is invalid or a Git plumbing call fails.
pub fn fold_bucket<M: GitMerger>(
    merger: &M,
    repo: Option<RepoId>,
    base_branch: &BranchName,
    base_sha: &GitOid,
    specs: &[MemberSpec],
    extra_edges: &[StackEdge],
) -> Result<FoldOutcome, FoldError<M::Error>> {
    let inputs = prepare_fold_inputs(base_branch, specs, extra_edges)?;
    let mut ctx = FoldContext::new(
        merger,
        base_sha,
        &inputs.members_by_branch,
        &inputs.parent_map,
    );

    let mut acc_tree = merger.resolve_tree(base_sha).map_err(FoldError::Git)?;
    let mut folded: Vec<BranchName> = Vec::new();
    let mut blocked_by: BTreeMap<BranchName, BranchName> = BTreeMap::new();
    let mut conflicts: Vec<ConflictReport> = Vec::new();
    let mut skipped_dependents: Vec<SkippedDependent> = Vec::new();

    for branch in &inputs.order {
        if let Some(root_blocker) = blocked_by.get(branch) {
            if let Some(member) = inputs.members_by_branch.get(branch) {
                skipped_dependents.push(SkippedDependent {
                    branch: branch.clone(),
                    pr: member.pr,
                    blocked_by: root_blocker.clone(),
                });
            }
            continue;
        }

        let Some(member) = inputs.members_by_branch.get(branch) else {
            return Err(FoldError::MemberNotFound(branch.clone()));
        };
        let mb = ctx.merge_base_for(branch)?;

        match merger
            .merge_tree(&mb, &acc_tree, &member.head_sha)
            .map_err(FoldError::Git)?
        {
            MergeTreeOutcome::Clean { tree_sha } => {
                acc_tree = tree_sha;
                folded.push(branch.clone());
            }
            MergeTreeOutcome::Conflict { files, .. } => {
                let attributions = ctx.attribute_conflict(
                    base_branch.as_str(),
                    branch,
                    &files,
                    &folded,
                    &inputs.all_edges,
                )?;
                let spec = inputs.specs_by_branch.get(branch).copied();
                conflicts.push(ConflictReport {
                    branch: branch.clone(),
                    pr: member.pr,
                    title: spec.and_then(|s| s.title.clone()),
                    files,
                    attributions,
                });
                for descendant in dag::descendants(branch, &inputs.all_edges) {
                    blocked_by
                        .entry(descendant)
                        .or_insert_with(|| branch.clone());
                }
            }
        }
    }

    ctx.finalize_outcome(
        repo,
        &acc_tree,
        &folded,
        &inputs,
        conflicts,
        skipped_dependents,
    )
}

/// Refolds an existing [`BucketManifest`] into its canonical `ForwardMinBranch` tree SHA
/// using ONLY `merge_tree` (zero `commit_tree` calls, writing zero orphan commits).
///
/// # Errors
/// Returns [`FoldError`] if refolding encounters a conflict or Git fails.
pub fn refold_tree<M: GitMerger>(
    merger: &M,
    manifest: &BucketManifest,
) -> Result<GitOid, FoldError<M::Error>> {
    let members_by_branch = member_map(manifest);
    let branches = manifest.member_branches();
    let order =
        dag::topological_order(&branches, manifest.edges(), TopoStrategy::ForwardMinBranch)?;
    let parent_map = build_single_parent_map(manifest.edges());
    let mut ctx = FoldContext::new(merger, manifest.base_sha(), &members_by_branch, &parent_map);

    let pass = ctx.fold_in_order(&order)?;
    if let Some((branch, files)) = pass.conflict {
        return Err(FoldError::RefoldConflict { branch, files });
    }
    Ok(pass.tree_sha)
}

/// Refolds an existing [`BucketManifest`] in deterministic forward order and creates a commit object.
///
/// Returns `(tree_sha, commit_sha)`.
///
/// # Errors
/// Returns [`FoldError`] if refolding encounters a conflict or Git fails.
pub fn refold_manifest<M: GitMerger>(
    merger: &M,
    manifest: &BucketManifest,
) -> Result<(GitOid, GitOid), FoldError<M::Error>> {
    let tree_sha = refold_tree(merger, manifest)?;
    let msg = format!(
        "git-bucket: refold {} members onto {}",
        manifest.members().len(),
        manifest.base_sha().short()
    );
    let commit_sha = merger
        .commit_tree(&tree_sha, manifest.base_sha(), &msg)
        .map_err(FoldError::Git)?;
    Ok((tree_sha, commit_sha))
}

/// Proves order independence by folding forward (`ForwardMinBranch`) and reverse (`ReverseMaxBranch`).
///
/// If reverse order hits an order-dependent conflict, returns `OrderProof` with
/// `identical: false`, `reverse_tree_sha: None`, and `reason: Some(...)` instead of erroring.
///
/// # Errors
/// Returns [`FoldError`] if forward order conflicts or Git fails.
pub fn verify_order_independence<M: GitMerger>(
    merger: &M,
    manifest: &BucketManifest,
) -> Result<OrderProof, FoldError<M::Error>> {
    let members_by_branch = member_map(manifest);
    let parent_map = build_single_parent_map(manifest.edges());
    let mut ctx = FoldContext::new(merger, manifest.base_sha(), &members_by_branch, &parent_map);
    ctx.prove_order_independence(&manifest.member_branches(), manifest.edges())
}

/// Adds a member (with optional `--after` edges) to an existing manifest and refolds cleanly.
///
/// # Errors
/// Returns [`FoldError`] if the branch already exists, dependencies are missing/cyclic, or refold conflicts.
pub fn add_member_and_refold<M: GitMerger>(
    merger: &M,
    manifest: &BucketManifest,
    member: ManifestMember,
    after: &[BranchName],
) -> Result<(BucketManifest, GitOid), FoldError<M::Error>> {
    let branch = member.branch.clone();
    if manifest.find_member(&branch).is_some() {
        return Err(FoldError::MemberAlreadyExists(branch));
    }

    let mut next_members = manifest.members().to_vec();
    next_members.push(member);

    let mut next_edges = manifest.edges().to_vec();
    for parent in after {
        next_edges.push(StackEdge {
            after: parent.clone(),
            member: branch.clone(),
        });
    }

    // Validate structure and acyclicity before touching Git.
    let candidate = BucketManifest::new(
        manifest.repo().cloned(),
        manifest.base_sha().clone(),
        next_members,
        next_edges,
        manifest.tree_sha().clone(),
    )?;
    let (tree_sha, commit_sha) = refold_manifest(merger, &candidate)?;
    let updated = BucketManifest::new(
        candidate.repo().cloned(),
        candidate.base_sha().clone(),
        candidate.members().to_vec(),
        candidate.edges().to_vec(),
        tree_sha,
    )?;
    Ok((updated, commit_sha))
}

/// Drops a member (and any stacked descendants depending on it) and refolds cleanly with zero rebases.
///
/// Returns `(updated_manifest, cascade_dropped_dependents, commit_sha)`.
///
/// # Errors
/// Returns [`FoldError`] if `target` is absent or refolding fails.
pub fn drop_member_and_refold<M: GitMerger>(
    merger: &M,
    manifest: &BucketManifest,
    target: &BranchName,
) -> Result<(BucketManifest, Vec<BranchName>, GitOid), FoldError<M::Error>> {
    if manifest.find_member(target).is_none() {
        return Err(FoldError::MemberNotFound(target.clone()));
    }

    let dependents = dag::descendants(target, manifest.edges());
    let mut removed = dependents.clone();
    removed.insert(target.clone());

    let next_members: Vec<ManifestMember> = manifest
        .members()
        .iter()
        .filter(|m| !removed.contains(&m.branch))
        .cloned()
        .collect();
    let next_edges: Vec<StackEdge> = manifest
        .edges()
        .iter()
        .filter(|e| !removed.contains(&e.after) && !removed.contains(&e.member))
        .cloned()
        .collect();

    let candidate = BucketManifest::new(
        manifest.repo().cloned(),
        manifest.base_sha().clone(),
        next_members,
        next_edges,
        manifest.tree_sha().clone(),
    )?;
    let (tree_sha, commit_sha) = refold_manifest(merger, &candidate)?;
    let updated = BucketManifest::new(
        candidate.repo().cloned(),
        candidate.base_sha().clone(),
        candidate.members().to_vec(),
        candidate.edges().to_vec(),
        tree_sha,
    )?;
    Ok((updated, dependents.into_iter().collect(), commit_sha))
}

/// Refolds a dependency-closed subset of `manifest` into its tree SHA using ONLY `merge_tree`
/// (zero `commit_tree` calls, zero orphan commits).
///
/// # Errors
/// Returns [`FoldError::MemberNotFound`], [`FoldError::PrefixNotClosed`], or a fold/Git error.
pub fn refold_prefix_tree<M: GitMerger>(
    merger: &M,
    manifest: &BucketManifest,
    prefix: &[BranchName],
) -> Result<GitOid, FoldError<M::Error>> {
    let sub_candidate = build_closed_prefix_manifest(manifest, prefix)?;
    refold_tree(merger, &sub_candidate)
}

/// Builds a sub-manifest containing only the specified dependency-closed prefix of members,
/// and refolds it (creating a commit object).
///
/// # Errors
/// Returns [`FoldError::MemberNotFound`], [`FoldError::PrefixNotClosed`], or a fold/Git error.
pub fn refold_prefix<M: GitMerger>(
    merger: &M,
    manifest: &BucketManifest,
    prefix: &[BranchName],
) -> Result<(BucketManifest, GitOid), FoldError<M::Error>> {
    let candidate = build_closed_prefix_manifest(manifest, prefix)?;
    let (tree_sha, commit_sha) = refold_manifest(merger, &candidate)?;
    let updated = BucketManifest::new(
        candidate.repo().cloned(),
        candidate.base_sha().clone(),
        candidate.members().to_vec(),
        candidate.edges().to_vec(),
        tree_sha,
    )?;
    Ok((updated, commit_sha))
}

impl BisectState {
    /// Starts a binary-search bisection assuming the full bucket (`ordered`) just failed.
    ///
    /// `ordered` must be in valid topological order with respect to `edges`.
    #[must_use]
    pub fn new(ordered: Vec<BranchName>, edges: Vec<StackEdge>) -> Self {
        let len = ordered.len();
        let phase = if len == 0 {
            BisectPhase::Done(BisectVerdict::Empty)
        } else if len == 1 {
            BisectPhase::VerifyBase
        } else {
            BisectPhase::Search { mid: len / 2 }
        };
        Self {
            ordered,
            edges,
            low: 0,
            high: len,
            base_verified_good: false,
            runs: 0,
            phase,
        }
    }

    /// Returns the next dependency-closed subset to test, or the final [`BisectVerdict`].
    #[must_use]
    pub fn next_action(&self) -> BisectAction {
        match &self.phase {
            BisectPhase::Search { mid } => BisectAction::TestPrefix {
                prefix: self.ordered.get(..*mid).unwrap_or_default().to_vec(),
                reason: "binary-search midpoint",
            },
            BisectPhase::VerifyBase => BisectAction::TestPrefix {
                prefix: Vec::new(),
                reason: "verify base commit passes",
            },
            BisectPhase::ProbeSolo { solo, .. } => BisectAction::TestPrefix {
                prefix: solo.clone(),
                reason: "probe candidate with ancestors on base",
            },
            BisectPhase::ConfirmPrefixFail { culprit_idx, .. } => BisectAction::TestPrefix {
                prefix: self
                    .ordered
                    .get(..=*culprit_idx)
                    .unwrap_or_default()
                    .to_vec(),
                reason: "confirm prefix failure reproduces (flake check)",
            },
            BisectPhase::SearchPartner { solo, mid, .. } => BisectAction::TestPrefix {
                prefix: union_prefix_and_solo(&self.ordered, *mid, solo),
                reason: "binary-search interacting partner",
            },
            BisectPhase::Done(verdict) => BisectAction::Finished(verdict.clone()),
        }
    }

    fn solo_subset_for(&self, culprit_idx: usize) -> Vec<BranchName> {
        let Some(culprit) = self.ordered.get(culprit_idx) else {
            return Vec::new();
        };
        let mut solo = dag::ancestors_ordered(culprit, &self.edges);
        solo.push(culprit.clone());
        solo
    }
}

/// Advances a [`BisectState`] with the observed [`ProbeOutcome`] and returns the next action.
#[must_use]
pub fn bisect_step(state: &mut BisectState, outcome: ProbeOutcome) -> BisectAction {
    if matches!(state.phase, BisectPhase::Done(_)) {
        return state.next_action();
    }
    state.runs += 1;

    match state.phase.clone() {
        BisectPhase::Search { mid } => step_search(state, mid, outcome),
        BisectPhase::VerifyBase => step_verify_base(state, outcome),
        BisectPhase::ProbeSolo { culprit_idx, solo } => {
            step_probe_solo(state, culprit_idx, solo, outcome);
        }
        BisectPhase::ConfirmPrefixFail { culprit_idx, solo } => {
            step_confirm_prefix(state, culprit_idx, solo, outcome);
        }
        BisectPhase::SearchPartner {
            culprit_idx,
            solo,
            partner_low,
            partner_high,
            mid,
        } => {
            step_search_partner(
                state,
                culprit_idx,
                solo,
                (partner_low, partner_high, mid),
                outcome,
            );
        }
        BisectPhase::Done(_) => {}
    }

    state.next_action()
}

fn step_search(state: &mut BisectState, mid: usize, outcome: ProbeOutcome) {
    match outcome {
        ProbeOutcome::Pass => state.low = mid,
        ProbeOutcome::Fail => state.high = mid,
    }
    if state.high.saturating_sub(state.low) <= 1 {
        if state.low == 0 && !state.base_verified_good {
            state.phase = BisectPhase::VerifyBase;
        } else {
            let solo = state.solo_subset_for(state.low);
            state.phase = BisectPhase::ProbeSolo {
                culprit_idx: state.low,
                solo,
            };
        }
    } else {
        let next_mid = state.low + (state.high - state.low) / 2;
        state.phase = BisectPhase::Search { mid: next_mid };
    }
}

fn step_verify_base(state: &mut BisectState, outcome: ProbeOutcome) {
    match outcome {
        ProbeOutcome::Pass => {
            state.base_verified_good = true;
            let solo = state.solo_subset_for(0);
            state.phase = BisectPhase::ProbeSolo {
                culprit_idx: 0,
                solo,
            };
        }
        ProbeOutcome::Fail => {
            state.phase = BisectPhase::Done(BisectVerdict::BaseAlreadyFails { runs: state.runs });
        }
    }
}

fn step_probe_solo(
    state: &mut BisectState,
    culprit_idx: usize,
    solo: Vec<BranchName>,
    outcome: ProbeOutcome,
) {
    match outcome {
        ProbeOutcome::Fail => {
            if let Some(member) = state.ordered.get(culprit_idx).cloned() {
                state.phase = BisectPhase::Done(BisectVerdict::Culprit {
                    member,
                    index: culprit_idx,
                    runs: state.runs,
                });
            } else {
                state.phase = BisectPhase::Done(BisectVerdict::Empty);
            }
        }
        ProbeOutcome::Pass => {
            if solo.len() > culprit_idx {
                let label = state
                    .ordered
                    .get(culprit_idx)
                    .map_or_else(|| "unknown".to_string(), ToString::to_string);
                state.phase = BisectPhase::Done(BisectVerdict::Flaky {
                    detail: format!("candidate culprit '{label}' passed on confirmation re-run"),
                    runs: state.runs,
                });
            } else {
                state.phase = BisectPhase::ConfirmPrefixFail { culprit_idx, solo };
            }
        }
    }
}

fn step_confirm_prefix(
    state: &mut BisectState,
    culprit_idx: usize,
    solo: Vec<BranchName>,
    outcome: ProbeOutcome,
) {
    match outcome {
        ProbeOutcome::Pass => {
            let label = state
                .ordered
                .get(culprit_idx)
                .map_or_else(|| "unknown".to_string(), ToString::to_string);
            state.phase = BisectPhase::Done(BisectVerdict::Flaky {
                detail: format!("prefix ending at '{label}' passed on confirmation re-run"),
                runs: state.runs,
            });
        }
        ProbeOutcome::Fail => {
            if culprit_idx <= 1 {
                finish_interacting_pair(state, 0, culprit_idx);
            } else {
                let mid = culprit_idx / 2;
                state.phase = BisectPhase::SearchPartner {
                    culprit_idx,
                    solo,
                    partner_low: 0,
                    partner_high: culprit_idx,
                    mid,
                };
            }
        }
    }
}

fn step_search_partner(
    state: &mut BisectState,
    culprit_idx: usize,
    solo: Vec<BranchName>,
    bounds: (usize, usize, usize),
    outcome: ProbeOutcome,
) {
    let (mut partner_low, mut partner_high, mid) = bounds;
    match outcome {
        ProbeOutcome::Pass => partner_low = mid,
        ProbeOutcome::Fail => partner_high = mid,
    }
    if partner_high.saturating_sub(partner_low) <= 1 {
        finish_interacting_pair(state, partner_low, culprit_idx);
    } else {
        let next_mid = partner_low + (partner_high - partner_low) / 2;
        state.phase = BisectPhase::SearchPartner {
            culprit_idx,
            solo,
            partner_low,
            partner_high,
            mid: next_mid,
        };
    }
}

fn finish_interacting_pair(state: &mut BisectState, partner_idx: usize, culprit_idx: usize) {
    match (
        state.ordered.get(partner_idx).cloned(),
        state.ordered.get(culprit_idx).cloned(),
    ) {
        (Some(member_a), Some(member_b)) => {
            state.phase = BisectPhase::Done(BisectVerdict::InteractingPair {
                member_a,
                member_b,
                runs: state.runs,
            });
        }
        _ => {
            state.phase = BisectPhase::Done(BisectVerdict::Empty);
        }
    }
}

fn union_prefix_and_solo(
    ordered: &[BranchName],
    prefix_len: usize,
    solo: &[BranchName],
) -> Vec<BranchName> {
    let mut keep: BTreeSet<&BranchName> = ordered
        .get(..prefix_len)
        .unwrap_or_default()
        .iter()
        .collect();
    for branch in solo {
        keep.insert(branch);
    }
    ordered
        .iter()
        .filter(|branch| keep.contains(branch))
        .cloned()
        .collect()
}

impl FoldCache {
    const fn new() -> Self {
        Self {
            merge_bases: BTreeMap::new(),
            touched_files: BTreeMap::new(),
        }
    }
}

impl<'a, M: GitMerger> FoldContext<'a, M> {
    const fn new(
        merger: &'a M,
        base_sha: &'a GitOid,
        members: &'a BTreeMap<BranchName, ManifestMember>,
        parent_map: &'a BTreeMap<BranchName, BranchName>,
    ) -> Self {
        Self {
            merger,
            base_sha,
            members,
            parent_map,
            cache: FoldCache::new(),
        }
    }

    fn merge_base_for(&mut self, branch: &BranchName) -> Result<GitOid, FoldError<M::Error>> {
        if let Some(cached) = self.cache.merge_bases.get(branch) {
            return Ok(cached.clone());
        }
        let Some(member) = self.members.get(branch) else {
            return Err(FoldError::MemberNotFound(branch.clone()));
        };
        let anchor = match self.parent_map.get(branch) {
            Some(parent_branch) => match self.members.get(parent_branch) {
                Some(parent) => &parent.head_sha,
                None => return Err(FoldError::MemberNotFound(parent_branch.clone())),
            },
            None => self.base_sha,
        };
        let mb = self
            .merger
            .merge_base(anchor, &member.head_sha)
            .map_err(FoldError::Git)?;
        self.cache.merge_bases.insert(branch.clone(), mb.clone());
        Ok(mb)
    }

    fn touched_files_for(
        &mut self,
        branch: &BranchName,
    ) -> Result<BTreeSet<String>, FoldError<M::Error>> {
        if let Some(cached) = self.cache.touched_files.get(branch) {
            return Ok(cached.clone());
        }
        let Some(member) = self.members.get(branch) else {
            return Err(FoldError::MemberNotFound(branch.clone()));
        };
        let mb = self.merge_base_for(branch)?;
        let files = self
            .merger
            .diff_names(&mb, &member.head_sha)
            .map_err(FoldError::Git)?;
        self.cache
            .touched_files
            .insert(branch.clone(), files.clone());
        Ok(files)
    }

    fn fold_in_order(&mut self, order: &[BranchName]) -> Result<TreeFoldPass, FoldError<M::Error>> {
        let mut acc_tree = self
            .merger
            .resolve_tree(self.base_sha)
            .map_err(FoldError::Git)?;
        for branch in order {
            let Some(member) = self.members.get(branch) else {
                return Err(FoldError::MemberNotFound(branch.clone()));
            };
            let mb = self.merge_base_for(branch)?;
            match self
                .merger
                .merge_tree(&mb, &acc_tree, &member.head_sha)
                .map_err(FoldError::Git)?
            {
                MergeTreeOutcome::Clean { tree_sha } => acc_tree = tree_sha,
                MergeTreeOutcome::Conflict { files, .. } => {
                    return Ok(TreeFoldPass {
                        tree_sha: acc_tree,
                        conflict: Some((branch.clone(), files)),
                    });
                }
            }
        }
        Ok(TreeFoldPass {
            tree_sha: acc_tree,
            conflict: None,
        })
    }

    fn prove_order_independence(
        &mut self,
        branches: &[BranchName],
        edges: &[StackEdge],
    ) -> Result<OrderProof, FoldError<M::Error>> {
        let (forward_order, reverse_order) = dag::dual_orders(branches, edges)?;

        let forward_pass = self.fold_in_order(&forward_order)?;
        if let Some((branch, files)) = forward_pass.conflict {
            return Err(FoldError::RefoldConflict { branch, files });
        }

        let reverse_pass = self.fold_in_order(&reverse_order)?;
        if let Some((branch, files)) = reverse_pass.conflict {
            return Ok(OrderProof {
                forward_order,
                forward_tree_sha: forward_pass.tree_sha,
                reverse_order,
                reverse_tree_sha: None,
                identical: false,
                reason: Some(format!(
                    "reverse fold conflicted on '{}' in files: {}",
                    branch,
                    files.join(", ")
                )),
            });
        }

        let identical = forward_pass.tree_sha == reverse_pass.tree_sha;
        let reason = if identical {
            None
        } else {
            Some("forward and reverse topological folds produced different tree SHAs".to_string())
        };
        Ok(OrderProof {
            forward_order,
            forward_tree_sha: forward_pass.tree_sha,
            reverse_order,
            reverse_tree_sha: Some(reverse_pass.tree_sha),
            identical,
            reason,
        })
    }

    fn finalize_outcome(
        &mut self,
        repo: Option<RepoId>,
        largest_subtree_tree: &GitOid,
        folded: &[BranchName],
        inputs: &FoldInputs<'_>,
        conflicts: Vec<ConflictReport>,
        skipped_dependents: Vec<SkippedDependent>,
    ) -> Result<FoldOutcome, FoldError<M::Error>> {
        let clean_set: BTreeSet<&BranchName> = folded.iter().collect();
        let clean_members: Vec<ManifestMember> = clean_set
            .iter()
            .filter_map(|branch| inputs.members_by_branch.get(*branch).cloned())
            .collect();
        let clean_edges: Vec<StackEdge> = inputs
            .all_edges
            .iter()
            .filter(|e| clean_set.contains(&e.after) && clean_set.contains(&e.member))
            .cloned()
            .collect();
        let clean_branches: Vec<BranchName> =
            clean_members.iter().map(|m| m.branch.clone()).collect();

        // Compute canonical tree_sha from ForwardMinBranch and check reverse order safely.
        // If ForwardMinBranch hits an order-dependent conflict when LargestSubtree succeeded,
        // keep the LargestSubtree tree and report order_proof.identical = false with reason.
        let (canonical_tree, order_proof) = match self
            .prove_order_independence(&clean_branches, &clean_edges)
        {
            Ok(proof) => (proof.forward_tree_sha.clone(), proof),
            Err(FoldError::RefoldConflict { branch, files }) => {
                let (forward_order, reverse_order) =
                    dag::dual_orders(&clean_branches, &clean_edges)?;
                let reverse_pass = self.fold_in_order(&reverse_order)?;
                let reverse_tree_sha = if reverse_pass.conflict.is_some() {
                    None
                } else {
                    Some(reverse_pass.tree_sha)
                };
                let proof = OrderProof {
                    forward_order,
                    forward_tree_sha: largest_subtree_tree.clone(),
                    reverse_order,
                    reverse_tree_sha,
                    identical: false,
                    reason: Some(format!(
                        "forward fold conflicted on '{branch}' in files: {} (order-dependent; LargestSubtree fold succeeded)",
                        files.join(", ")
                    )),
                };
                (largest_subtree_tree.clone(), proof)
            }
            Err(err) => return Err(err),
        };

        let manifest = BucketManifest::new(
            repo,
            self.base_sha.clone(),
            clean_members,
            clean_edges,
            canonical_tree,
        )?;
        let commit_msg = format!(
            "git-bucket: fold {} clean members onto {}",
            manifest.members().len(),
            self.base_sha.short()
        );
        let commit_sha = self
            .merger
            .commit_tree(manifest.tree_sha(), self.base_sha, &commit_msg)
            .map_err(FoldError::Git)?;

        Ok(FoldOutcome {
            manifest,
            commit_sha,
            all_detected_edges: inputs.all_edges.clone(),
            conflicts,
            skipped_dependents,
            order_proof,
        })
    }

    fn attribute_conflict(
        &mut self,
        base_branch: &str,
        conflict_branch: &BranchName,
        conflict_files: &[String],
        folded: &[BranchName],
        all_edges: &[StackEdge],
    ) -> Result<Vec<CollisionAttribution>, FoldError<M::Error>> {
        let Some(member) = self.members.get(conflict_branch) else {
            return Err(FoldError::MemberNotFound(conflict_branch.clone()));
        };
        let target = ConflictTarget {
            branch: conflict_branch,
            head_sha: member.head_sha.clone(),
            merge_base: self.merge_base_for(conflict_branch)?,
            ancestors: dag::ancestors_ordered(conflict_branch, all_edges),
            all_edges,
        };
        let mut acc = AttributionAcc::default();

        // Step 1: test against fold(base_sha, ancestors) so base-drift conflicts on stacked
        // branches are never missed, while distinguishing direct parent collisions.
        self.attribute_anchor_conflict(base_branch, &target, &mut acc)?;

        // Step 2: partition folded non-ancestor members by direct filename overlap vs fallback.
        let candidates =
            self.partition_conflict_candidates(conflict_files, folded, &target.ancestors)?;

        // Step 3: surgical delta check on primary candidates.
        for candidate in &candidates.primary {
            self.check_candidate_collision(candidate, &target, &mut acc)?;
        }

        // Step 4: rename / delete-modify fallback whenever ANY file in conflict_files remains uncovered.
        if has_uncovered_files(conflict_files, &acc.covered) {
            for candidate in &candidates.fallback {
                self.check_candidate_collision(candidate, &target, &mut acc)?;
            }
        }

        // Step 5: multi-way fallback for any files still uncovered after pairwise checks.
        let uncovered: Vec<String> = conflict_files
            .iter()
            .filter(|file| !acc.covered.contains(file.as_str()))
            .cloned()
            .collect();
        if !uncovered.is_empty() && !folded.is_empty() {
            acc.record(ConflictPartner::MultiWay(folded.to_vec()), uncovered);
        }

        Ok(acc.attributions)
    }

    fn attribute_anchor_conflict(
        &mut self,
        base_branch: &str,
        target: &ConflictTarget<'_>,
        acc: &mut AttributionAcc,
    ) -> Result<(), FoldError<M::Error>> {
        let ancestor_pass = self.fold_in_order(&target.ancestors)?;
        if ancestor_pass.conflict.is_some() {
            return Ok(());
        }
        let MergeTreeOutcome::Conflict { files, .. } = self
            .merger
            .merge_tree(
                &target.merge_base,
                &ancestor_pass.tree_sha,
                &target.head_sha,
            )
            .map_err(FoldError::Git)?
        else {
            return Ok(());
        };

        let Some(parent_branch) = self.parent_map.get(target.branch) else {
            acc.record(ConflictPartner::Base(base_branch.to_string()), files);
            return Ok(());
        };
        let Some(parent_member) = self.members.get(parent_branch) else {
            return Err(FoldError::MemberNotFound(parent_branch.clone()));
        };
        let parent_tree = self
            .merger
            .resolve_tree(&parent_member.head_sha)
            .map_err(FoldError::Git)?;
        let parent_conflict_files: BTreeSet<String> = match self
            .merger
            .merge_tree(&target.merge_base, &parent_tree, &target.head_sha)
            .map_err(FoldError::Git)?
        {
            MergeTreeOutcome::Conflict { files: pf, .. } => pf.into_iter().collect(),
            MergeTreeOutcome::Clean { .. } => BTreeSet::new(),
        };

        let direct_parent: Vec<String> = files
            .iter()
            .filter(|f| parent_conflict_files.contains(f.as_str()))
            .cloned()
            .collect();
        let base_drift: Vec<String> = files
            .iter()
            .filter(|f| !parent_conflict_files.contains(f.as_str()))
            .cloned()
            .collect();

        if !direct_parent.is_empty() {
            acc.record(
                ConflictPartner::Member(parent_branch.clone()),
                direct_parent,
            );
        }
        if !base_drift.is_empty() {
            acc.record(ConflictPartner::Base(base_branch.to_string()), base_drift);
        }
        Ok(())
    }

    fn partition_conflict_candidates(
        &mut self,
        conflict_files: &[String],
        folded: &[BranchName],
        ancestors: &[BranchName],
    ) -> Result<ConflictCandidates, FoldError<M::Error>> {
        let ancestor_set: BTreeSet<&BranchName> = ancestors.iter().collect();
        let conflict_file_set: BTreeSet<&str> = conflict_files.iter().map(String::as_str).collect();
        let mut primary = Vec::new();
        let mut fallback = Vec::new();
        for candidate in folded {
            if ancestor_set.contains(candidate) {
                continue;
            }
            let touched = self.touched_files_for(candidate)?;
            if touched
                .iter()
                .any(|path| conflict_file_set.contains(path.as_str()))
            {
                primary.push(candidate.clone());
            } else {
                fallback.push(candidate.clone());
            }
        }
        Ok(ConflictCandidates { primary, fallback })
    }

    fn check_candidate_collision(
        &mut self,
        candidate: &BranchName,
        target: &ConflictTarget<'_>,
        acc: &mut AttributionAcc,
    ) -> Result<(), FoldError<M::Error>> {
        let Some(candidate_member) = self.members.get(candidate) else {
            return Err(FoldError::MemberNotFound(candidate.clone()));
        };
        let candidate_head = candidate_member.head_sha.clone();
        let base_order = shared_ancestor_order(candidate, &target.ancestors, target.all_edges)?;
        let base_pass = self.fold_in_order(&base_order)?;
        if base_pass.conflict.is_some() {
            return Ok(());
        }
        let base_tree = base_pass.tree_sha;

        let baseline_files: BTreeSet<String> = match self
            .merger
            .merge_tree(&target.merge_base, &base_tree, &target.head_sha)
            .map_err(FoldError::Git)?
        {
            MergeTreeOutcome::Conflict { files, .. } => files.into_iter().collect(),
            MergeTreeOutcome::Clean { .. } => BTreeSet::new(),
        };

        let cand_mb = self.merge_base_for(candidate)?;
        let tree_with_cand = match self
            .merger
            .merge_tree(&cand_mb, &base_tree, &candidate_head)
            .map_err(FoldError::Git)?
        {
            MergeTreeOutcome::Clean { tree_sha } => tree_sha,
            MergeTreeOutcome::Conflict { .. } => return Ok(()),
        };

        if let MergeTreeOutcome::Conflict { files, .. } = self
            .merger
            .merge_tree(&target.merge_base, &tree_with_cand, &target.head_sha)
            .map_err(FoldError::Git)?
        {
            let introduced: Vec<String> = files
                .into_iter()
                .filter(|f| !baseline_files.contains(f))
                .collect();
            if !introduced.is_empty() {
                acc.record(ConflictPartner::Member(candidate.clone()), introduced);
            }
        }
        Ok(())
    }
}

impl AttributionAcc {
    fn record(&mut self, partner: ConflictPartner, files: Vec<String>) {
        for file in &files {
            self.covered.insert(file.clone());
        }
        self.attributions
            .push(CollisionAttribution { partner, files });
    }
}

fn has_uncovered_files(conflict_files: &[String], covered: &BTreeSet<String>) -> bool {
    conflict_files
        .iter()
        .any(|file| !covered.contains(file.as_str()))
}

fn prepare_fold_inputs<'a, E: Error + Send + Sync + 'static>(
    base_branch: &BranchName,
    specs: &'a [MemberSpec],
    extra_edges: &[StackEdge],
) -> Result<FoldInputs<'a>, FoldError<E>> {
    let detected = dag::detect_edges(specs, base_branch);
    let mut edge_set: BTreeSet<StackEdge> = detected.edges.into_iter().collect();
    for edge in extra_edges {
        edge_set.insert(edge.clone());
    }
    let all_edges: Vec<StackEdge> = edge_set.into_iter().collect();

    let mut specs_by_branch: BTreeMap<BranchName, &'a MemberSpec> = BTreeMap::new();
    let mut members_by_branch: BTreeMap<BranchName, ManifestMember> = BTreeMap::new();
    for spec in specs {
        if specs_by_branch.insert(spec.branch.clone(), spec).is_some() {
            return Err(FoldError::MemberAlreadyExists(spec.branch.clone()));
        }
        members_by_branch.insert(
            spec.branch.clone(),
            ManifestMember {
                branch: spec.branch.clone(),
                head_sha: spec.head_sha.clone(),
                pr: spec.pr,
            },
        );
    }

    let branches: Vec<BranchName> = members_by_branch.keys().cloned().collect();
    let order = dag::topological_order(&branches, &all_edges, TopoStrategy::LargestSubtree)?;
    let parent_map = build_single_parent_map(&all_edges);

    Ok(FoldInputs {
        all_edges,
        specs_by_branch,
        members_by_branch,
        order,
        parent_map,
    })
}

fn build_closed_prefix_manifest<E: Error + Send + Sync + 'static>(
    manifest: &BucketManifest,
    prefix: &[BranchName],
) -> Result<BucketManifest, FoldError<E>> {
    let mut keep = BTreeSet::new();
    for branch in prefix {
        if manifest.find_member(branch).is_none() {
            return Err(FoldError::MemberNotFound(branch.clone()));
        }
        keep.insert(branch.clone());
    }

    for edge in manifest.edges() {
        if keep.contains(&edge.member) && !keep.contains(&edge.after) {
            return Err(FoldError::PrefixNotClosed {
                member: edge.member.clone(),
                missing_dependency: edge.after.clone(),
            });
        }
    }

    let members: Vec<ManifestMember> = manifest
        .members()
        .iter()
        .filter(|m| keep.contains(&m.branch))
        .cloned()
        .collect();
    let edges: Vec<StackEdge> = manifest
        .edges()
        .iter()
        .filter(|e| keep.contains(&e.after) && keep.contains(&e.member))
        .cloned()
        .collect();

    Ok(BucketManifest::new(
        manifest.repo().cloned(),
        manifest.base_sha().clone(),
        members,
        edges,
        manifest.tree_sha().clone(),
    )?)
}

fn member_map(manifest: &BucketManifest) -> BTreeMap<BranchName, ManifestMember> {
    manifest
        .members()
        .iter()
        .cloned()
        .map(|m| (m.branch.clone(), m))
        .collect()
}

fn build_single_parent_map(edges: &[StackEdge]) -> BTreeMap<BranchName, BranchName> {
    let mut counts: BTreeMap<&BranchName, Vec<&BranchName>> = BTreeMap::new();
    for edge in edges {
        counts.entry(&edge.member).or_default().push(&edge.after);
    }
    let mut single_parent = BTreeMap::new();
    for (child, parents) in counts {
        // Multi-parent members anchor on base_sha so all parent deltas are preserved.
        if let [only_parent] = parents.as_slice() {
            single_parent.insert(child.clone(), (*only_parent).clone());
        }
    }
    single_parent
}

fn shared_ancestor_order(
    candidate: &BranchName,
    pr_ancestors: &[BranchName],
    all_edges: &[StackEdge],
) -> Result<Vec<BranchName>, DagError> {
    let mut set: BTreeSet<BranchName> = pr_ancestors.iter().cloned().collect();
    for ancestor in dag::ancestors_ordered(candidate, all_edges) {
        set.insert(ancestor);
    }
    set.remove(candidate);
    let members: Vec<BranchName> = set.iter().cloned().collect();
    let sub_edges: Vec<StackEdge> = all_edges
        .iter()
        .filter(|e| set.contains(&e.after) && set.contains(&e.member))
        .cloned()
        .collect();
    dag::topological_order(&members, &sub_edges, TopoStrategy::ForwardMinBranch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::PrNumber;

    fn br(name: &str) -> Result<BranchName, Box<dyn Error>> {
        Ok(BranchName::new(name)?)
    }

    #[test]
    fn bisect_isolates_culprit_in_log_n_steps_with_solo_confirmation() -> Result<(), Box<dyn Error>>
    {
        let ordered: Vec<BranchName> = (1..=8)
            .map(|n| br(&format!("feat/m-{n}")))
            .collect::<Result<_, _>>()?;
        let culprit = br("feat/m-6")?;
        let mut state = BisectState::new(ordered, Vec::new());
        let mut action = state.next_action();

        let verdict = loop {
            match action {
                BisectAction::TestPrefix { prefix, .. } => {
                    let outcome = if prefix.contains(&culprit) {
                        ProbeOutcome::Fail
                    } else {
                        ProbeOutcome::Pass
                    };
                    action = bisect_step(&mut state, outcome);
                }
                BisectAction::Finished(v) => break v,
            }
        };

        assert_eq!(
            verdict,
            BisectVerdict::Culprit {
                member: culprit,
                index: 5,
                runs: 4, // 3 binary-search probes + 1 solo probe confirming culprit alone
            }
        );
        Ok(())
    }

    #[test]
    fn bisect_detects_interacting_pair() -> Result<(), Box<dyn Error>> {
        let ordered: Vec<BranchName> = (1..=8)
            .map(|n| br(&format!("feat/m-{n}")))
            .collect::<Result<_, _>>()?;
        let member_a = br("feat/m-2")?;
        let member_b = br("feat/m-6")?;
        let mut state = BisectState::new(ordered, Vec::new());
        let mut action = state.next_action();

        let verdict = loop {
            match action {
                BisectAction::TestPrefix { prefix, .. } => {
                    // Passes when only member_a or only member_b is present; fails only when BOTH are present.
                    let outcome = if prefix.contains(&member_a) && prefix.contains(&member_b) {
                        ProbeOutcome::Fail
                    } else {
                        ProbeOutcome::Pass
                    };
                    action = bisect_step(&mut state, outcome);
                }
                BisectAction::Finished(v) => break v,
            }
        };

        assert_eq!(
            verdict,
            BisectVerdict::InteractingPair {
                member_a,
                member_b,
                runs: 7,
            }
        );
        Ok(())
    }

    #[test]
    fn bisect_detects_flaky_failure_and_broken_base() -> Result<(), Box<dyn Error>> {
        let ordered: Vec<BranchName> = (1..=8)
            .map(|n| br(&format!("feat/m-{n}")))
            .collect::<Result<_, _>>()?;
        let mut flaky = BisectState::new(ordered.clone(), Vec::new());
        let mut step_num = 0usize;
        let mut action = flaky.next_action();
        let flaky_verdict = loop {
            match action {
                BisectAction::TestPrefix { prefix, .. } => {
                    step_num += 1;
                    // Fails only on search probes containing m-6, passes on solo and confirmation runs.
                    let outcome = if step_num < 4 && prefix.contains(&br("feat/m-6")?) {
                        ProbeOutcome::Fail
                    } else {
                        ProbeOutcome::Pass
                    };
                    action = bisect_step(&mut flaky, outcome);
                }
                BisectAction::Finished(v) => break v,
            }
        };
        assert!(matches!(flaky_verdict, BisectVerdict::Flaky { .. }));

        let mut broken_base = BisectState::new(ordered, Vec::new());
        let mut action = broken_base.next_action();
        let base_verdict = loop {
            match action {
                BisectAction::TestPrefix { .. } => {
                    action = bisect_step(&mut broken_base, ProbeOutcome::Fail);
                }
                BisectAction::Finished(v) => break v,
            }
        };
        assert!(matches!(
            base_verdict,
            BisectVerdict::BaseAlreadyFails { .. }
        ));
        Ok(())
    }

    #[derive(Debug)]
    struct FakeGitError;

    impl std::fmt::Display for FakeGitError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("fake git error")
        }
    }

    impl Error for FakeGitError {}

    /// Minimal in-memory `GitMerger` tracking folded member bitmasks inside the 40-hex OID.
    struct FakeMerger {
        base_oid: GitOid,
        member_oids: BTreeMap<GitOid, u64>,
        conflict_pair: (u64, u64),
        conflict_file: String,
        forbid_commit_tree: bool,
    }

    impl FakeMerger {
        fn oid_for_mask(mask: u64) -> Result<GitOid, FakeGitError> {
            GitOid::new(format!("{mask:040x}")).map_err(|_| FakeGitError)
        }

        fn mask_of(&self, oid: &GitOid) -> u64 {
            if oid == &self.base_oid {
                return 0;
            }
            if let Some(&id) = self.member_oids.get(oid) {
                return 1u64 << id;
            }
            u64::from_str_radix(oid.as_str().trim_start_matches('0'), 16).unwrap_or(0)
        }
    }

    impl GitMerger for FakeMerger {
        type Error = FakeGitError;

        fn resolve_tree(&self, oid: &GitOid) -> Result<GitOid, Self::Error> {
            Ok(oid.clone())
        }

        fn merge_base(&self, left: &GitOid, _right: &GitOid) -> Result<GitOid, Self::Error> {
            Ok(left.clone())
        }

        fn merge_tree(
            &self,
            _merge_base: &GitOid,
            left: &GitOid,
            right: &GitOid,
        ) -> Result<MergeTreeOutcome, Self::Error> {
            let combined = self.mask_of(left) | self.mask_of(right);
            let (a, b) = self.conflict_pair;
            let both_present = (combined & (1u64 << a)) != 0 && (combined & (1u64 << b)) != 0;
            let tree_sha = Self::oid_for_mask(combined)?;
            if both_present {
                Ok(MergeTreeOutcome::Conflict {
                    tree_sha,
                    files: vec![self.conflict_file.clone()],
                })
            } else {
                Ok(MergeTreeOutcome::Clean { tree_sha })
            }
        }

        fn commit_tree(
            &self,
            tree: &GitOid,
            _parent: &GitOid,
            _message: &str,
        ) -> Result<GitOid, Self::Error> {
            if self.forbid_commit_tree {
                return Err(FakeGitError);
            }
            Ok(tree.clone())
        }

        fn diff_names(
            &self,
            _base: &GitOid,
            head: &GitOid,
        ) -> Result<BTreeSet<String>, Self::Error> {
            let mut set = BTreeSet::new();
            if let Some(&id) = self.member_oids.get(head)
                && (id == self.conflict_pair.0 || id == self.conflict_pair.1)
            {
                set.insert(self.conflict_file.clone());
            }
            Ok(set)
        }
    }

    struct SampleFixture {
        merger: FakeMerger,
        base_oid: GitOid,
        main: BranchName,
        specs: Vec<MemberSpec>,
    }

    fn sample_fixture() -> Result<SampleFixture, Box<dyn Error>> {
        let base_oid = GitOid::new("0".repeat(40))?;
        let oid1 = GitOid::new("1".repeat(40))?;
        let oid2 = GitOid::new("2".repeat(40))?;
        let oid3 = GitOid::new("3".repeat(40))?;
        let oid4 = GitOid::new("4".repeat(40))?;

        let merger = FakeMerger {
            base_oid: base_oid.clone(),
            member_oids: BTreeMap::from([
                (oid1.clone(), 1),
                (oid2.clone(), 2),
                (oid3.clone(), 3),
                (oid4.clone(), 4),
            ]),
            conflict_pair: (1, 3),
            conflict_file: "src/shared.rs".to_string(),
            forbid_commit_tree: false,
        };

        let main = br("main")?;
        let specs = vec![
            MemberSpec {
                branch: br("feat/a")?,
                head_sha: oid1,
                base_branch: Some(main.clone()),
                pr: Some(PrNumber::new(1)?),
                title: None,
                is_draft: false,
            },
            MemberSpec {
                branch: br("feat/a-child")?,
                head_sha: oid2,
                base_branch: Some(br("feat/a")?),
                pr: Some(PrNumber::new(2)?),
                title: None,
                is_draft: false,
            },
            MemberSpec {
                branch: br("feat/conflict")?,
                head_sha: oid3,
                base_branch: Some(main.clone()),
                pr: Some(PrNumber::new(3)?),
                title: None,
                is_draft: false,
            },
            MemberSpec {
                branch: br("feat/conflict-child")?,
                head_sha: oid4,
                base_branch: Some(br("feat/conflict")?),
                pr: Some(PrNumber::new(4)?),
                title: None,
                is_draft: false,
            },
        ];
        Ok(SampleFixture {
            merger,
            base_oid,
            main,
            specs,
        })
    }

    #[test]
    fn fold_attributes_root_collision_and_skips_dependents() -> Result<(), Box<dyn Error>> {
        let fx = sample_fixture()?;
        let outcome = fold_bucket(
            &fx.merger,
            Some(RepoId::new("acme/app")?),
            &fx.main,
            &fx.base_oid,
            &fx.specs,
            &[],
        )?;
        assert_eq!(
            outcome.manifest.member_branches(),
            vec![br("feat/a")?, br("feat/a-child")?]
        );
        assert!(outcome.order_proof.identical);
        assert_eq!(outcome.conflicts.len(), 1);
        assert_eq!(
            outcome.conflicts.first().map(|c| &c.branch),
            Some(&br("feat/conflict")?)
        );
        assert_eq!(
            outcome
                .conflicts
                .first()
                .and_then(|c| c.attributions.first())
                .map(|a| &a.partner),
            Some(&ConflictPartner::Member(br("feat/a")?))
        );
        assert_eq!(outcome.skipped_dependents.len(), 1);
        assert_eq!(
            outcome
                .skipped_dependents
                .first()
                .map(|s| (&s.branch, &s.blocked_by)),
            Some((&br("feat/conflict-child")?, &br("feat/conflict")?))
        );
        Ok(())
    }

    #[test]
    fn refold_tree_writes_no_commits_checks_prefix_closure_and_drops_cleanly()
    -> Result<(), Box<dyn Error>> {
        let fx = sample_fixture()?;
        let outcome = fold_bucket(
            &fx.merger,
            Some(RepoId::new("acme/app")?),
            &fx.main,
            &fx.base_oid,
            &fx.specs,
            &[],
        )?;

        let no_commit_merger = FakeMerger {
            forbid_commit_tree: true,
            ..fx.merger
        };
        let tree_only = refold_tree(&no_commit_merger, &outcome.manifest)?;
        assert_eq!(tree_only, *outcome.manifest.tree_sha());

        let unclosed =
            refold_prefix_tree(&no_commit_merger, &outcome.manifest, &[br("feat/a-child")?]);
        assert!(matches!(unclosed, Err(FoldError::PrefixNotClosed { .. })));

        let normal_merger = FakeMerger {
            forbid_commit_tree: false,
            ..no_commit_merger
        };
        let (dropped, cascaded, _) =
            drop_member_and_refold(&normal_merger, &outcome.manifest, &br("feat/a")?)?;
        assert_eq!(dropped.members().len(), 0);
        assert_eq!(cascaded, vec![br("feat/a-child")?]);
        Ok(())
    }

    /// Merger that conflicts only when `right` is applied after `forbidden_prior_mask` is already in `left`.
    struct OrderSensitiveMerger {
        base_oid: GitOid,
        member_oids: BTreeMap<GitOid, u64>,
        forbidden_prior_mask: u64,
        sensitive_id: u64,
    }

    impl OrderSensitiveMerger {
        fn oid_for_mask(mask: u64) -> Result<GitOid, FakeGitError> {
            GitOid::new(format!("{mask:040x}")).map_err(|_| FakeGitError)
        }

        fn mask_of(&self, oid: &GitOid) -> u64 {
            if oid == &self.base_oid {
                return 0;
            }
            if let Some(&id) = self.member_oids.get(oid) {
                return 1u64 << id;
            }
            u64::from_str_radix(oid.as_str().trim_start_matches('0'), 16).unwrap_or(0)
        }
    }

    impl GitMerger for OrderSensitiveMerger {
        type Error = FakeGitError;

        fn resolve_tree(&self, oid: &GitOid) -> Result<GitOid, Self::Error> {
            Ok(oid.clone())
        }

        fn merge_base(&self, left: &GitOid, _right: &GitOid) -> Result<GitOid, Self::Error> {
            Ok(left.clone())
        }

        fn merge_tree(
            &self,
            _merge_base: &GitOid,
            left: &GitOid,
            right: &GitOid,
        ) -> Result<MergeTreeOutcome, Self::Error> {
            let left_mask = self.mask_of(left);
            let right_mask = self.mask_of(right);
            let combined = left_mask | right_mask;
            let tree_sha = Self::oid_for_mask(combined)?;
            if right_mask == (1u64 << self.sensitive_id)
                && (left_mask & self.forbidden_prior_mask) == self.forbidden_prior_mask
            {
                return Ok(MergeTreeOutcome::Conflict {
                    tree_sha,
                    files: vec!["order_sensitive.txt".to_string()],
                });
            }
            Ok(MergeTreeOutcome::Clean { tree_sha })
        }

        fn commit_tree(
            &self,
            tree: &GitOid,
            _parent: &GitOid,
            _message: &str,
        ) -> Result<GitOid, Self::Error> {
            Ok(tree.clone())
        }

        fn diff_names(
            &self,
            _base: &GitOid,
            _head: &GitOid,
        ) -> Result<BTreeSet<String>, Self::Error> {
            Ok(BTreeSet::new())
        }
    }

    #[test]
    fn fold_handles_forward_order_conflict_when_largest_subtree_succeeds()
    -> Result<(), Box<dyn Error>> {
        // LargestSubtree folds [z-parent, z-child, a-solo] cleanly.
        // ForwardMinBranch folds [a-solo, z-parent, z-child] and conflicts on z-parent after a-solo.
        let base_oid = GitOid::new("0".repeat(40))?;
        let oid_solo = GitOid::new("a".repeat(40))?;
        let oid_parent = GitOid::new("b".repeat(40))?;
        let oid_child = GitOid::new("c".repeat(40))?;

        let merger = OrderSensitiveMerger {
            base_oid: base_oid.clone(),
            member_oids: BTreeMap::from([
                (oid_solo.clone(), 1),
                (oid_parent.clone(), 2),
                (oid_child.clone(), 3),
            ]),
            forbidden_prior_mask: 1u64 << 1,
            sensitive_id: 2,
        };

        let main = br("main")?;
        let specs = vec![
            MemberSpec {
                branch: br("a-solo")?,
                head_sha: oid_solo,
                base_branch: Some(main.clone()),
                pr: None,
                title: None,
                is_draft: false,
            },
            MemberSpec {
                branch: br("z-parent")?,
                head_sha: oid_parent,
                base_branch: Some(main.clone()),
                pr: None,
                title: None,
                is_draft: false,
            },
            MemberSpec {
                branch: br("z-child")?,
                head_sha: oid_child,
                base_branch: Some(br("z-parent")?),
                pr: None,
                title: None,
                is_draft: false,
            },
        ];

        let outcome = fold_bucket(&merger, None, &main, &base_oid, &specs, &[])?;
        assert_eq!(outcome.manifest.members().len(), 3);
        assert!(!outcome.order_proof.identical);
        assert!(
            outcome
                .order_proof
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("z-parent") && r.contains("order_sensitive.txt"))
        );
        let expected_tree = OrderSensitiveMerger::oid_for_mask((1 << 1) | (1 << 2) | (1 << 3))?;
        assert_eq!(*outcome.manifest.tree_sha(), expected_tree);
        Ok(())
    }
}
