use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

use bucket_core::dag::{self, DagError};
use bucket_core::types::{
    BranchName, BucketManifest, GitOid, ManifestMember, MemberSpec, PrNumber, RepoId, StackEdge,
    ValidationError,
};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors produced when querying GitHub or executing landing plans via `gh`.
#[derive(Debug, Error)]
pub(crate) enum GithubError {
    #[error("failed to execute gh {command}: {source}")]
    Spawn {
        command: String,
        #[source]
        source: std::io::Error,
    },

    #[error("gh {command} exited with status {code}: {stderr}")]
    CommandFailed {
        command: String,
        code: i32,
        stderr: String,
    },

    #[error("invalid PR list JSON: {0}")]
    InvalidJson(String),

    #[error("invalid PR record from GitHub: {0}")]
    InvalidPr(#[from] ValidationError),

    #[error(transparent)]
    Dag(#[from] DagError),

    #[error("{0}")]
    Plan(String),
}

/// Merge strategy for `gh pr merge --auto`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum MergeMethod {
    Squash,
    Merge,
    Rebase,
}

/// Single wave of PRs eligible to enqueue in GitHub Merge Queue together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LandWave {
    pub(crate) wave: usize,
    pub(crate) members: Vec<LandPrTarget>,
    pub(crate) commands: Vec<String>,
}

/// Pull request target inside a [`LandWave`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LandPrTarget {
    pub(crate) pr: PrNumber,
    pub(crate) branch: BranchName,
    pub(crate) head_sha: GitOid,
}

/// Per-PR execution status returned when `--apply` enqueues a wave.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LandPrResult {
    pub(crate) pr: PrNumber,
    pub(crate) branch: BranchName,
    pub(crate) enqueued: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

/// Topological Merge Queue enqueue plan respecting mini-stack edges.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LandPlan {
    pub(crate) repo: RepoId,
    pub(crate) method: MergeMethod,
    pub(crate) dry_run: bool,
    pub(crate) total_prs: usize,
    pub(crate) selected_wave: Option<usize>,
    pub(crate) waves: Vec<LandWave>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) results: Vec<LandPrResult>,
}

#[derive(Debug, Deserialize)]
struct RawOwner {
    login: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawGhPr {
    number: u64,
    #[serde(default)]
    title: Option<String>,
    head_ref_name: String,
    #[serde(default)]
    base_ref_name: Option<String>,
    head_ref_oid: String,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    is_cross_repository: bool,
    #[serde(default)]
    head_repository_owner: Option<RawOwner>,
}

const GH_PR_LIST_FIELDS: &str = "number,title,headRefName,baseRefName,headRefOid,baseRefOid,isDraft,isCrossRepository,headRepositoryOwner";

/// High default limit so `gh pr list` paginates through all open PRs instead of silently truncating at 100.
pub(crate) const DEFAULT_PR_FETCH_LIMIT: u32 = 10_000;

/// Filters forwarded to `gh pr list` when fetching open PRs.
#[derive(Debug, Default, Clone)]
pub(crate) struct PrFetchFilter {
    pub(crate) limit: Option<u32>,
    pub(crate) labels: Vec<String>,
    pub(crate) author: Option<String>,
    pub(crate) search: Option<String>,
}

/// Native GitHub Stack metadata returned by `repos/<owner>/<repo>/stacks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GithubStack {
    pub(crate) number: u64,
    pub(crate) open: bool,
    pub(crate) pr_numbers: Vec<PrNumber>,
}

/// Client-side PR/stack subset selection applied before folding.
#[derive(Debug, Default, Clone)]
pub(crate) struct PrSelection {
    pub(crate) prs: Vec<PrNumber>,
    pub(crate) stacks: Vec<u64>,
    pub(crate) exclude: Vec<String>,
    pub(crate) no_drafts: bool,
}

#[derive(Debug, Deserialize)]
struct RawGithubStackPr {
    number: u64,
    #[serde(default)]
    state: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawGithubStack {
    number: u64,
    #[serde(default = "default_true")]
    open: bool,
    #[serde(default)]
    pull_requests: Vec<RawGithubStackPr>,
}

const fn default_true() -> bool {
    true
}

impl MergeMethod {
    pub(crate) const fn flag(self) -> &'static str {
        match self {
            Self::Squash => "--squash",
            Self::Merge => "--merge",
            Self::Rebase => "--rebase",
        }
    }
}

/// Parses JSON produced by `gh pr list --json ...` into fork-safe validated [`MemberSpec`] items.
///
/// Cross-repository (fork) PR branches are qualified as `fork/<owner>/<headRefName>` so two forks
/// sharing the same branch name (for example `fix`) never collide and never falsely satisfy a
/// same-repo PR's `baseRefName`.
pub(crate) fn parse_open_prs_json(
    raw: &str,
    repo: Option<&RepoId>,
) -> Result<Vec<MemberSpec>, GithubError> {
    let items: Vec<RawGhPr> =
        serde_json::from_str(raw).map_err(|err| GithubError::InvalidJson(err.to_string()))?;
    let mut specs = Vec::with_capacity(items.len());
    for item in items {
        let pr = PrNumber::new(item.number)?;
        let head_owner = item
            .head_repository_owner
            .as_ref()
            .map(|owner| owner.login.as_str());
        let is_fork = item.is_cross_repository
            || repo.is_some_and(|r| {
                head_owner.is_some_and(|owner| !owner.eq_ignore_ascii_case(r.owner()))
            });

        let branch_raw = if is_fork {
            match head_owner {
                Some(owner) if !owner.is_empty() => {
                    format!("fork/{owner}/{}", item.head_ref_name)
                }
                _ => format!("fork/pr-{}/{}", item.number, item.head_ref_name),
            }
        } else {
            item.head_ref_name
        };

        let base_branch = match item.base_ref_name {
            Some(ref name) if !name.is_empty() => Some(BranchName::new(name)?),
            _ => None,
        };
        specs.push(MemberSpec {
            branch: BranchName::new(branch_raw)?,
            head_sha: GitOid::new(item.head_ref_oid)?,
            base_branch,
            pr: Some(pr),
            title: item.title,
            is_draft: item.is_draft,
        });
    }
    Ok(specs)
}

/// Fetches open PRs read-only using `gh pr list`, paginating all open PRs by default.
pub(crate) fn fetch_open_prs(
    repo: &RepoId,
    filter: &PrFetchFilter,
) -> Result<Vec<MemberSpec>, GithubError> {
    let limit = filter.limit.unwrap_or(DEFAULT_PR_FETCH_LIMIT);
    let limit_str = limit.to_string();
    let mut args = vec![
        "pr".to_string(),
        "list".to_string(),
        "--repo".to_string(),
        repo.as_str().to_string(),
        "--state".to_string(),
        "open".to_string(),
        "--limit".to_string(),
        limit_str,
        "--json".to_string(),
        GH_PR_LIST_FIELDS.to_string(),
    ];
    for label in &filter.labels {
        args.push("--label".to_string());
        args.push(label.clone());
    }
    if let Some(ref author) = filter.author {
        args.push("--author".to_string());
        args.push(author.clone());
    }
    if let Some(ref search) = filter.search {
        args.push("--search".to_string());
        args.push(search.clone());
    }

    let output = Command::new("gh")
        .args(&args)
        .output()
        .map_err(|source| GithubError::Spawn {
            command: "pr list".to_string(),
            source,
        })?;
    let code = output.status.code().unwrap_or(-1);
    if code != 0 {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(GithubError::CommandFailed {
            command: "pr list".to_string(),
            code,
            stderr,
        });
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|_| GithubError::InvalidJson("non-UTF-8 output from gh pr list".to_string()))?;
    parse_open_prs_json(&stdout, Some(repo))
}

/// Parses JSON from `gh api repos/<owner>/<repo>/stacks` (either a single array or `--paginate --slurp` pages).
pub(crate) fn parse_stacks_json(raw: &str) -> Result<Vec<GithubStack>, GithubError> {
    let raw_stacks: Vec<RawGithubStack> =
        if let Ok(pages) = serde_json::from_str::<Vec<Vec<RawGithubStack>>>(raw) {
            pages.into_iter().flatten().collect()
        } else {
            serde_json::from_str::<Vec<RawGithubStack>>(raw)
                .map_err(|err| GithubError::InvalidJson(format!("invalid stacks JSON: {err}")))?
        };

    let mut stacks = Vec::with_capacity(raw_stacks.len());
    for item in raw_stacks {
        let mut pr_numbers = Vec::with_capacity(item.pull_requests.len());
        for pr in item.pull_requests {
            if pr
                .state
                .as_deref()
                .is_some_and(|st| !st.eq_ignore_ascii_case("open"))
            {
                continue;
            }
            pr_numbers.push(PrNumber::new(pr.number)?);
        }
        stacks.push(GithubStack {
            number: item.number,
            open: item.open,
            pr_numbers,
        });
    }
    Ok(stacks)
}

/// Fetches native GitHub Stacks read-only using `gh api --paginate --slurp`.
pub(crate) fn fetch_open_stacks(repo: &RepoId) -> Result<Vec<GithubStack>, GithubError> {
    let endpoint = format!("repos/{}/stacks", repo.as_str());
    let output = Command::new("gh")
        .args(["api", "--paginate", "--slurp", &endpoint])
        .output()
        .map_err(|source| GithubError::Spawn {
            command: format!("api {endpoint}"),
            source,
        })?;
    let code = output.status.code().unwrap_or(-1);
    if code != 0 {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(GithubError::CommandFailed {
            command: format!("api {endpoint}"),
            code,
            stderr,
        });
    }
    let stdout = String::from_utf8(output.stdout)
        .map_err(|_| GithubError::InvalidJson("non-UTF-8 output from gh api stacks".to_string()))?;
    parse_stacks_json(&stdout)
}

/// Filters candidate PR specs by `--prs`, `--stacks`, `--no-drafts`, and `--exclude`,
/// returning the selected specs and any ordered stack edges derived from selected GitHub Stacks.
pub(crate) fn select_pr_specs(
    specs: Vec<MemberSpec>,
    selection: &PrSelection,
    open_stacks: &[GithubStack],
) -> Result<(Vec<MemberSpec>, Vec<StackEdge>), GithubError> {
    let by_pr: BTreeMap<PrNumber, &BranchName> = specs
        .iter()
        .filter_map(|s| s.pr.map(|pr| (pr, &s.branch)))
        .collect();

    let mut stack_edges = Vec::new();
    let has_explicit_include = !selection.prs.is_empty() || !selection.stacks.is_empty();
    let mut include_prs = BTreeSet::new();

    if has_explicit_include {
        for &pr in &selection.prs {
            if !by_pr.contains_key(&pr) {
                return Err(GithubError::Plan(format!(
                    "requested PR #{pr} was not found among the fetched open PRs"
                )));
            }
            include_prs.insert(pr);
        }

        for &stack_num in &selection.stacks {
            let Some(stack) = open_stacks.iter().find(|s| s.number == stack_num && s.open) else {
                return Err(GithubError::Plan(format!(
                    "stack #{stack_num} was not found among open GitHub stacks"
                )));
            };
            let mut present_branches = Vec::with_capacity(stack.pr_numbers.len());
            for &pr in &stack.pr_numbers {
                if let Some(&branch) = by_pr.get(&pr) {
                    include_prs.insert(pr);
                    present_branches.push(branch.clone());
                }
            }
            for pair in present_branches.windows(2) {
                if let [parent, child] = pair {
                    stack_edges.push(StackEdge {
                        after: parent.clone(),
                        member: child.clone(),
                    });
                }
            }
        }
    }

    let mut excluded_prs = BTreeSet::new();
    let mut excluded_branches = BTreeSet::new();
    for raw in &selection.exclude {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let pr_candidate = trimmed.strip_prefix('#').unwrap_or(trimmed);
        if let Ok(pr) = pr_candidate.parse::<PrNumber>() {
            excluded_prs.insert(pr);
        } else {
            excluded_branches.insert(trimmed.to_string());
        }
    }

    let filtered: Vec<MemberSpec> = specs
        .into_iter()
        .filter(|spec| {
            if has_explicit_include && !spec.pr.is_some_and(|pr| include_prs.contains(&pr)) {
                return false;
            }
            if selection.no_drafts && spec.is_draft {
                return false;
            }
            if spec.pr.is_some_and(|pr| excluded_prs.contains(&pr)) {
                return false;
            }
            if excluded_branches.contains(spec.branch.as_str()) {
                return false;
            }
            true
        })
        .collect();

    let kept_branches: BTreeSet<&BranchName> = filtered.iter().map(|s| &s.branch).collect();
    stack_edges.retain(|e| kept_branches.contains(&e.after) && kept_branches.contains(&e.member));

    Ok((filtered, stack_edges))
}

/// Plans GitHub Merge Queue waves respecting mini-stack dependencies.
///
/// With `--apply`, defaults to selecting Wave 1 ONLY (or explicit `--wave <N>`) so stacked
/// children never merge prematurely into parent feature branches before Wave 1 lands.
pub(crate) fn plan_land(
    manifest: &BucketManifest,
    method: MergeMethod,
    requested_wave: Option<usize>,
    apply: bool,
) -> Result<LandPlan, GithubError> {
    let repo = manifest.repo().cloned().ok_or_else(|| {
        GithubError::Plan("cannot land an offline bucket without a repository slug".to_string())
    })?;

    let members_by_branch: BTreeMap<&BranchName, &ManifestMember> =
        manifest.members().iter().map(|m| (&m.branch, m)).collect();

    let waves_raw = dag::topological_waves(&manifest.member_branches(), manifest.edges())?;
    let mut waves = Vec::with_capacity(waves_raw.len());
    for (idx, branches) in waves_raw.into_iter().enumerate() {
        let mut targets = Vec::with_capacity(branches.len());
        let mut commands = Vec::with_capacity(branches.len());
        for branch in branches {
            let member = members_by_branch
                .get(&branch)
                .copied()
                .ok_or_else(|| GithubError::Plan(format!("missing member '{branch}'")))?;
            let pr = member.pr.ok_or_else(|| {
                GithubError::Plan(format!(
                    "member '{}' has no GitHub PR number; cannot enqueue in GitHub Merge Queue",
                    member.branch
                ))
            })?;
            commands.push(format!(
                "gh pr merge {pr} --repo {repo} --auto {} --match-head-commit {}",
                method.flag(),
                member.head_sha
            ));
            targets.push(LandPrTarget {
                pr,
                branch,
                head_sha: member.head_sha.clone(),
            });
        }
        waves.push(LandWave {
            wave: idx + 1,
            members: targets,
            commands,
        });
    }

    let selected_wave = if apply {
        Some(requested_wave.unwrap_or(1))
    } else {
        requested_wave
    };

    if let Some(wave_num) = selected_wave
        && (wave_num == 0 || wave_num > waves.len())
    {
        return Err(GithubError::Plan(format!(
            "requested wave {wave_num} is out of range (bucket has {} waves)",
            waves.len()
        )));
    }

    Ok(LandPlan {
        repo,
        method,
        dry_run: !apply,
        total_prs: manifest.members().len(),
        selected_wave,
        waves,
        results: Vec::new(),
    })
}

/// Enqueues ONLY the selected wave (Wave 1 by default, or explicit `--wave <N>`) via
/// `gh pr merge --auto --match-head-commit <head_sha>`, recording per-PR status even on partial failure.
pub(crate) fn apply_land(plan: &mut LandPlan) -> Result<(), GithubError> {
    apply_land_with(plan, |repo, target, method| {
        let pr_str = target.pr.to_string();
        let output = Command::new("gh")
            .args([
                "pr",
                "merge",
                &pr_str,
                "--repo",
                repo.as_str(),
                "--auto",
                method.flag(),
                "--match-head-commit",
                target.head_sha.as_str(),
            ])
            .output()
            .map_err(|source| format!("failed to execute gh pr merge {}: {source}", target.pr))?;
        let code = output.status.code().unwrap_or(-1);
        if code != 0 {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(format!(
                "gh pr merge {} exited with status {code}: {stderr}",
                target.pr
            ));
        }
        Ok(())
    })
}

fn apply_land_with<F>(plan: &mut LandPlan, mut enqueue: F) -> Result<(), GithubError>
where
    F: FnMut(&RepoId, &LandPrTarget, MergeMethod) -> Result<(), String>,
{
    let wave_num = plan.selected_wave.unwrap_or(1);
    let Some(wave) = plan.waves.iter().find(|w| w.wave == wave_num) else {
        return Err(GithubError::Plan(format!(
            "wave {wave_num} not found in land plan"
        )));
    };

    let targets = wave.members.clone();
    let mut results = Vec::with_capacity(targets.len());
    for target in targets {
        match enqueue(&plan.repo, &target, plan.method) {
            Ok(()) => results.push(LandPrResult {
                pr: target.pr,
                branch: target.branch,
                enqueued: true,
                error: None,
            }),
            Err(err) => results.push(LandPrResult {
                pr: target.pr,
                branch: target.branch,
                enqueued: false,
                error: Some(err),
            }),
        }
    }
    plan.results = results;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bucket_core::types::StackEdge;

    fn oid(seed: u8) -> Result<GitOid, Box<dyn std::error::Error>> {
        Ok(GitOid::new(format!("{seed:02x}").repeat(20))?)
    }

    #[test]
    fn fork_prs_with_same_branch_name_never_collide_or_hijack_parent()
    -> Result<(), Box<dyn std::error::Error>> {
        let json = r#"[
            {
                "number": 10,
                "headRefName": "fix",
                "baseRefName": "main",
                "headRefOid": "1111111111111111111111111111111111111111",
                "isCrossRepository": true,
                "headRepositoryOwner": { "login": "alice" }
            },
            {
                "number": 11,
                "headRefName": "fix",
                "baseRefName": "main",
                "headRefOid": "2222222222222222222222222222222222222222",
                "isCrossRepository": true,
                "headRepositoryOwner": { "login": "bob" }
            },
            {
                "number": 12,
                "headRefName": "fix",
                "baseRefName": "main",
                "headRefOid": "3333333333333333333333333333333333333333",
                "isCrossRepository": false,
                "headRepositoryOwner": { "login": "acme" }
            },
            {
                "number": 13,
                "headRefName": "fix-child",
                "baseRefName": "fix",
                "headRefOid": "4444444444444444444444444444444444444444",
                "isCrossRepository": false,
                "headRepositoryOwner": { "login": "acme" }
            }
        ]"#;

        let repo = RepoId::new("acme/app")?;
        let specs = parse_open_prs_json(json, Some(&repo))?;
        let branches: Vec<&str> = specs.iter().map(|s| s.branch.as_str()).collect();
        assert_eq!(
            branches,
            vec!["fork/alice/fix", "fork/bob/fix", "fix", "fix-child"]
        );

        let detected = dag::detect_edges(&specs, &BranchName::new("main")?);
        assert_eq!(
            detected.edges,
            vec![StackEdge {
                after: BranchName::new("fix")?,
                member: BranchName::new("fix-child")?,
            }]
        );
        Ok(())
    }

    #[test]
    fn land_defaults_to_wave_one_and_reports_partial_failures()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut members = Vec::new();
        for idx in 1..=5u64 {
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

        // Dry-run shows all 3 waves with --match-head-commit pinned to each PR's head_sha.
        let dry = plan_land(&manifest, MergeMethod::Squash, None, false)?;
        assert!(dry.dry_run);
        assert_eq!(dry.waves.len(), 3);
        assert_eq!(dry.selected_wave, None);
        for wave in &dry.waves {
            for (target, cmd) in wave.members.iter().zip(&wave.commands) {
                let expected_flag = format!("--match-head-commit {}", target.head_sha);
                assert!(
                    cmd.contains(&expected_flag),
                    "expected '{expected_flag}' in dry-run command '{cmd}'"
                );
            }
        }

        // Apply defaults to Wave 1 ONLY (PRs #1, #4, #5 — never Wave 2 #2 or Wave 3 #3!).
        let mut plan = plan_land(&manifest, MergeMethod::Squash, None, true)?;
        assert!(!plan.dry_run);
        assert_eq!(plan.selected_wave, Some(1));

        let mut attempted = Vec::new();
        apply_land_with(&mut plan, |_repo, target, _method| {
            attempted.push((target.pr.get(), target.head_sha.clone()));
            if target.pr.get() == 4 {
                Err("required checks pending".to_string())
            } else {
                Ok(())
            }
        })?;

        assert_eq!(attempted, vec![(1, oid(1)?), (4, oid(4)?), (5, oid(5)?)]);
        assert_eq!(plan.results.len(), 3);
        assert!(plan.results.first().is_some_and(|r| r.enqueued));
        assert!(
            plan.results
                .get(1)
                .is_some_and(|r| !r.enqueued && r.error.is_some())
        );
        assert!(plan.results.get(2).is_some_and(|r| r.enqueued));

        // Explicit --wave 2 selects Wave 2; out-of-range wave errors cleanly.
        let wave2 = plan_land(&manifest, MergeMethod::Squash, Some(2), true)?;
        assert_eq!(wave2.selected_wave, Some(2));
        assert!(plan_land(&manifest, MergeMethod::Squash, Some(99), true).is_err());
        Ok(())
    }

    #[test]
    fn select_pr_specs_mixes_stacks_prs_and_excludes_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        let stacks_json = r#"[
            [
                {
                    "number": 72,
                    "open": true,
                    "pull_requests": [
                        { "number": 69, "state": "open" },
                        { "number": 70, "state": "open" },
                        { "number": 71, "state": "open" }
                    ]
                }
            ]
        ]"#;
        let stacks = parse_stacks_json(stacks_json)?;
        assert_eq!(stacks.len(), 1);
        assert_eq!(stacks.first().map(|s| s.pr_numbers.len()), Some(3));

        let make_spec = |num: u64,
                         branch: &str,
                         is_draft: bool|
         -> Result<MemberSpec, Box<dyn std::error::Error>> {
            Ok(MemberSpec {
                branch: BranchName::new(branch)?,
                head_sha: oid(u8::try_from(num)?)?,
                base_branch: Some(BranchName::new("main")?),
                pr: Some(PrNumber::new(num)?),
                title: None,
                is_draft,
            })
        };

        let specs = vec![
            make_spec(5, "feat/solo", false)?,
            make_spec(12, "feat/draft", true)?,
            make_spec(69, "stack/a-1", false)?,
            make_spec(70, "stack/a-2", false)?,
            make_spec(71, "stack/a-3", false)?,
            make_spec(99, "feat/unrelated", false)?,
        ];

        let selection = PrSelection {
            prs: vec![PrNumber::new(5)?, PrNumber::new(12)?],
            stacks: vec![72],
            exclude: vec!["#71".to_string()],
            no_drafts: true,
        };
        let (selected, edges) = select_pr_specs(specs, &selection, &stacks)?;
        let selected_prs: Vec<u64> = selected
            .iter()
            .filter_map(|s| s.pr.map(PrNumber::get))
            .collect();
        assert_eq!(selected_prs, vec![5, 69, 70]);
        assert_eq!(
            edges,
            vec![StackEdge {
                after: BranchName::new("stack/a-1")?,
                member: BranchName::new("stack/a-2")?,
            }]
        );
        Ok(())
    }
}
