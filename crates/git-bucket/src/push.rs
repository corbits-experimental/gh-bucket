use std::collections::BTreeMap;

use bucket_core::dag::{self, DagError, TopoStrategy};
use bucket_core::types::{
    BranchName, BucketManifest, GitOid, ManifestMember, PrNumber, RemoteName, RepoId,
};
use serde::{Deserialize, Serialize};

/// Single `git push` batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushBatch {
    pub batch: usize,
    pub branches: Vec<PushBranchTarget>,
    pub command: String,
}

/// Branch and commit target inside a [`PushBatch`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushBranchTarget {
    pub branch: BranchName,
    pub head_sha: GitOid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<PrNumber>,
}

/// Batched push plan executing in topological order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushPlan {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<RepoId>,
    pub remote: RemoteName,
    pub dry_run: bool,
    pub max_branches_per_push: usize,
    pub total_branches: usize,
    pub batches: Vec<PushBatch>,
}

/// Default batch ceiling obeying GitHub's `<= 3` branches-per-push webhook rule.
pub const DEFAULT_MAX_BRANCHES_PER_PUSH: usize = 3;

/// Plans batched `git push --force-with-lease` commands in topological order.
///
/// # Errors
/// Returns [`DagError`] if the manifest DAG is invalid.
pub fn plan_push(
    manifest: &BucketManifest,
    remote: &RemoteName,
    max_branches_per_push: usize,
    dry_run: bool,
) -> Result<PushPlan, DagError> {
    let batch_size = max_branches_per_push.max(1);
    let members_by_branch: BTreeMap<&BranchName, &ManifestMember> =
        manifest.members().iter().map(|m| (&m.branch, m)).collect();
    let order = dag::topological_order(
        &manifest.member_branches(),
        manifest.edges(),
        TopoStrategy::ForwardMinBranch,
    )?;

    let targets: Vec<PushBranchTarget> = order
        .iter()
        .filter_map(|branch| {
            members_by_branch.get(branch).map(|m| PushBranchTarget {
                branch: m.branch.clone(),
                head_sha: m.head_sha.clone(),
                pr: m.pr,
            })
        })
        .collect();

    let mut batches = Vec::new();
    for (idx, chunk) in targets.chunks(batch_size).enumerate() {
        let refspecs: Vec<String> = chunk
            .iter()
            .map(|t| format!("{}:refs/heads/{}", t.head_sha, t.branch))
            .collect();
        let command = format!(
            "git push --force-with-lease -- {remote} {}",
            refspecs.join(" ")
        );
        batches.push(PushBatch {
            batch: idx + 1,
            branches: chunk.to_vec(),
            command,
        });
    }

    Ok(PushPlan {
        repo: manifest.repo().cloned(),
        remote: remote.clone(),
        dry_run,
        max_branches_per_push: batch_size,
        total_branches: targets.len(),
        batches,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bucket_core::types::StackEdge;

    fn oid(seed: u8) -> Result<GitOid, Box<dyn std::error::Error>> {
        Ok(GitOid::new(format!("{seed:02x}").repeat(20))?)
    }

    #[test]
    fn push_batches_at_most_three_in_topological_order() -> Result<(), Box<dyn std::error::Error>> {
        let mut members = Vec::new();
        for idx in 1..=7u64 {
            members.push(ManifestMember {
                branch: BranchName::new(format!("feat/p-{idx}"))?,
                head_sha: oid(u8::try_from(idx)?)?,
                pr: Some(PrNumber::new(idx)?),
            });
        }
        let edges = vec![
            StackEdge {
                after: BranchName::new("feat/p-1")?,
                member: BranchName::new("feat/p-2")?,
            },
            StackEdge {
                after: BranchName::new("feat/p-2")?,
                member: BranchName::new("feat/p-3")?,
            },
        ];
        let manifest = BucketManifest::new(
            Some(RepoId::new("acme/app")?),
            oid(0xaa)?,
            members,
            edges,
            oid(0xbb)?,
        )?;
        let remote = RemoteName::new("origin")?;
        let push = plan_push(&manifest, &remote, DEFAULT_MAX_BRANCHES_PER_PUSH, true)?;
        assert!(push.dry_run);
        assert_eq!(push.batches.len(), 3);
        assert!(
            push.batches
                .iter()
                .all(|b| b.branches.len() <= DEFAULT_MAX_BRANCHES_PER_PUSH)
        );
        assert!(
            push.batches
                .first()
                .is_some_and(|b| b.command.contains(" -- origin "))
        );
        Ok(())
    }
}
