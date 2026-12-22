mod github;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::process::ExitCode;

use bucket_core::token;
use bucket_core::types::{
    BranchName, BucketManifest, BucketToken, GitOid, ManifestMember, MemberSpec, PrNumber, RepoId,
    StackEdge,
};
use clap::{Args, Parser, Subcommand};
use git_bucket::commands::{
    self, CheckArgs, CheckoutArgs, CliError, InspectArgs, PinArgs, PinsArgs, PushArgs,
};
use git_bucket::git::GitCli;
use git_bucket::ui::{
    section_heading, status_badge, styled_accent, styled_bold, styled_kv, styled_muted,
};
use squelch::SquelchArgs;
use squelch::style::{Align, Card, Palette, Table};
use thiserror::Error;

use crate::github::{GithubError, LandPlan, MergeMethod, PrFetchFilter, PrSelection};

#[derive(Debug, Error)]
enum GhCliError {
    #[error(transparent)]
    Core(#[from] CliError),

    #[error(transparent)]
    Github(#[from] GithubError),

    #[error("PR #{0} is not present in this bucket")]
    PrNotInBucket(PrNumber),

    #[error(
        "partial merge queue failure: {failed} of {total} PRs in wave {wave} failed to enqueue"
    )]
    PartialLandFailure {
        wave: usize,
        failed: usize,
        total: usize,
    },
}

#[derive(Debug, Parser)]
#[command(
    name = "gh-bucket",
    version,
    about = "GitHub CLI extension for stateless, order-independent PR bucket folding, conflict attribution, bisection, and Merge Queue waves"
)]
struct Cli {
    #[command(flatten)]
    squelch: SquelchArgs,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Fold open GitHub PRs onto a base commit, attribute conflicts, and emit a unified gb1_ token.
    Create(GhCreateArgs),

    /// Decode and display the members, PRs, SHAs, and edges inside a gb1_ token.
    #[command(visible_alias = "decode")]
    Inspect(InspectArgs),

    /// Add a PR or branch to an existing bucket token and refold immediately.
    Add(GhAddArgs),

    /// Drop a PR (via --pr) or branch (via --branch) and any stacked dependents with zero rebases.
    Drop(GhDropArgs),

    /// Materialize a byte-identical combined tree from ONLY a token and verify `disk_tree_sha == token.tree_sha`.
    Checkout(CheckoutArgs),

    /// Verify order independence, optionally run a test command in an isolated checkout, and bisect failures.
    Check(CheckArgs),

    /// Save a named bucket token into a pins catalog file.
    Pin(PinArgs),

    /// List saved pins or diff two named pins.
    Pins(PinsArgs),

    /// Plan (or apply) batched `git push --force-with-lease` commands obeying GitHub's <=3 branches rule.
    Push(PushArgs),

    /// Plan (or safely enqueue Wave 1 / --wave N) in GitHub Merge Queue respecting mini-stack edges.
    Land(GhLandArgs),
}

#[derive(Debug, Args)]
struct GhCreateArgs {
    /// GitHub repository (`owner/repo`). Inferred from origin remote when omitted.
    #[arg(long)]
    repo: Option<RepoId>,

    /// Path to local Git repository or bare clone.
    #[arg(long, default_value = ".")]
    repo_dir: PathBuf,

    /// Base branch name used for mini-stack detection and default base SHA.
    #[arg(long, default_value = "main")]
    base: BranchName,

    /// Explicit 40-char base commit SHA (defaults to rev-parse of --base).
    #[arg(long)]
    base_sha: Option<GitOid>,

    /// Read open PRs from a `gh pr list --json` file instead of calling `gh`.
    #[arg(long)]
    prs_json: Option<PathBuf>,

    /// Optional cap on open PRs fetched from `gh pr list` (paginates all open PRs when omitted).
    #[arg(long)]
    limit: Option<u32>,

    /// Select specific PR numbers to fold (repeatable or comma-separated; combines with --stacks).
    #[arg(long = "prs", alias = "pr", value_delimiter = ',')]
    prs: Vec<PrNumber>,

    /// Select native GitHub Stack numbers to fold (repeatable or comma-separated; combines with --prs).
    #[arg(long = "stacks", alias = "stack", value_delimiter = ',')]
    stacks: Vec<u64>,

    /// Exclude specific PR numbers (e.g. 42 or #42) or branch names (repeatable or comma-separated).
    #[arg(long = "exclude", value_delimiter = ',')]
    exclude: Vec<String>,

    /// Filter open PRs by GitHub label (repeatable).
    #[arg(long = "label")]
    labels: Vec<String>,

    /// Filter open PRs by GitHub author login.
    #[arg(long)]
    author: Option<String>,

    /// Filter open PRs with a GitHub search query (`gh pr list --search`).
    #[arg(long)]
    search: Option<String>,

    /// Exclude draft pull requests.
    #[arg(long)]
    no_drafts: bool,

    /// Explicit mini-stack dependency as CHILD:PARENT (PR numbers or branch names, repeatable).
    #[arg(long = "after")]
    after: Vec<String>,

    /// Allow emitting a partial bucket token even when conflicts make the selected set non-composable.
    #[arg(long)]
    force: bool,
}

#[derive(Debug, Args)]
struct GhAddArgs {
    /// Existing bucket token (`gb1_...`).
    #[arg(long)]
    token: BucketToken,

    /// Optional GitHub PR number metadata.
    #[arg(long)]
    pr: Option<PrNumber>,

    /// Branch name for the PR.
    #[arg(long)]
    branch: BranchName,

    /// 40-char head commit SHA (defaults to rev-parse of --branch).
    #[arg(long)]
    head: Option<GitOid>,

    /// Parent PR number or branch name this PR depends on (repeatable).
    #[arg(long = "after")]
    after: Vec<String>,

    /// Path to local Git repository or bare clone.
    #[arg(long, default_value = ".")]
    repo_dir: PathBuf,
}

#[derive(Debug, Args)]
struct GhDropArgs {
    /// Existing bucket token (`gb1_...`).
    #[arg(long)]
    token: BucketToken,

    /// Pull request number to drop (shorthand resolving to its branch in the token).
    #[arg(long, required_unless_present = "branch", conflicts_with = "branch")]
    pr: Option<PrNumber>,

    /// Branch name to drop.
    #[arg(long, required_unless_present = "pr", conflicts_with = "pr")]
    branch: Option<BranchName>,

    /// Path to local Git repository or bare clone.
    #[arg(long, default_value = ".")]
    repo_dir: PathBuf,
}

#[derive(Debug, Args)]
struct GhLandArgs {
    /// Bucket token (`gb1_...`).
    token: BucketToken,

    /// Merge method passed to `gh pr merge --auto`.
    #[arg(long, value_enum, default_value_t = MergeMethod::Squash)]
    method: MergeMethod,

    /// Specific 1-indexed wave to target (with `--apply`, defaults to Wave 1 ONLY).
    #[arg(long)]
    wave: Option<usize>,

    /// Print the Merge Queue wave plan without modifying GitHub (default).
    #[arg(long, conflicts_with = "apply")]
    dry_run: bool,

    /// Execute `gh pr merge --auto` for Wave 1 (or explicit `--wave <N>`).
    #[arg(long)]
    apply: bool,
}

fn run(cli: &Cli) -> Result<(), GhCliError> {
    let squelch = &cli.squelch;
    match &cli.command {
        Command::Create(args) => run_gh_create(args, squelch),
        Command::Inspect(args) => Ok(commands::run_inspect(args, squelch)?),
        Command::Add(args) => run_gh_add(args, squelch),
        Command::Drop(args) => run_gh_drop(args, squelch),
        Command::Checkout(args) => Ok(commands::run_checkout(args, squelch)?),
        Command::Check(args) => Ok(commands::run_check(args, squelch)?),
        Command::Pin(args) => Ok(commands::run_pin(args, squelch)?),
        Command::Pins(args) => Ok(commands::run_pins(args, squelch)?),
        Command::Push(args) => Ok(commands::run_push(args, squelch)?),
        Command::Land(args) => run_gh_land(args, squelch),
    }
}

fn run_gh_create(args: &GhCreateArgs, squelch: &SquelchArgs) -> Result<(), GhCliError> {
    let git = GitCli::open(&args.repo_dir).map_err(CliError::from)?;
    let repo = args.repo.clone().or_else(|| git.infer_repo_id());
    let base_sha = match &args.base_sha {
        Some(oid) => oid.clone(),
        None => git
            .rev_parse_commit(args.base.as_str())
            .map_err(CliError::from)?,
    };

    let raw_specs = if let Some(path) = &args.prs_json {
        let raw = fs::read_to_string(path).map_err(|source| CliError::Io {
            path: path.clone(),
            source,
        })?;
        github::parse_open_prs_json(&raw, repo.as_ref())?
    } else {
        let repo_id = repo.as_ref().ok_or_else(|| {
            CliError::Usage(
                "could not infer GitHub repo from origin remote; pass --repo owner/repo"
                    .to_string(),
            )
        })?;
        let filter = PrFetchFilter {
            limit: args.limit,
            labels: args.labels.clone(),
            author: args.author.clone(),
            search: args.search.clone(),
        };
        github::fetch_open_prs(repo_id, &filter)?
    };

    let open_stacks = if args.stacks.is_empty() {
        Vec::new()
    } else {
        let repo_id = repo.as_ref().ok_or_else(|| {
            CliError::Usage(
                "--stacks requires a GitHub repo; pass --repo owner/repo or set origin remote"
                    .to_string(),
            )
        })?;
        github::fetch_open_stacks(repo_id)?
    };

    let selection = PrSelection {
        prs: args.prs.clone(),
        stacks: args.stacks.clone(),
        exclude: args.exclude.clone(),
        no_drafts: args.no_drafts,
    };
    let (specs, mut extra_edges) = github::select_pr_specs(raw_specs, &selection, &open_stacks)?;
    extra_edges.extend(resolve_create_after_edges(&args.after, &specs)?);

    commands::run_create_with_specs(
        &git,
        repo,
        args.base.clone(),
        base_sha,
        &specs,
        &extra_edges,
        args.force,
        squelch,
    )?;
    Ok(())
}

fn run_gh_add(args: &GhAddArgs, squelch: &SquelchArgs) -> Result<(), GhCliError> {
    let manifest = token::decode_token(&args.token).map_err(CliError::from)?;
    let git = GitCli::open(&args.repo_dir).map_err(CliError::from)?;
    let head_sha = match &args.head {
        Some(oid) => oid.clone(),
        None => git
            .rev_parse_commit(args.branch.as_str())
            .map_err(CliError::from)?,
    };
    let after = resolve_manifest_refs(&args.after, &manifest)?;
    let member = ManifestMember {
        branch: args.branch.clone(),
        head_sha,
        pr: args.pr,
    };

    commands::run_add_member(&git, &manifest, member, &after, squelch)?;
    Ok(())
}

fn run_gh_drop(args: &GhDropArgs, squelch: &SquelchArgs) -> Result<(), GhCliError> {
    let branch = match (&args.branch, args.pr) {
        (Some(branch), _) => branch.clone(),
        (None, Some(pr)) => {
            let manifest = token::decode_token(&args.token).map_err(CliError::from)?;
            manifest
                .find_member_by_pr(pr)
                .ok_or(GhCliError::PrNotInBucket(pr))?
                .branch
                .clone()
        }
        (None, None) => {
            return Err(GhCliError::Core(CliError::Usage(
                "drop requires either --pr <N> or --branch <NAME>".to_string(),
            )));
        }
    };
    commands::run_drop_branch(&args.token, &branch, &args.repo_dir, squelch)?;
    Ok(())
}

fn run_gh_land(args: &GhLandArgs, squelch: &SquelchArgs) -> Result<(), GhCliError> {
    let manifest = token::decode_token(&args.token).map_err(CliError::from)?;
    let mut plan = github::plan_land(&manifest, args.method, args.wave, args.apply)?;

    if args.apply {
        github::apply_land(&mut plan)?;
    }

    commands::emit_output(squelch, &plan, format_land_human)?;

    let failed = plan.results.iter().filter(|r| !r.enqueued).count();
    if failed > 0 {
        return Err(GhCliError::PartialLandFailure {
            wave: plan.selected_wave.unwrap_or(1),
            failed,
            total: plan.results.len(),
        });
    }
    Ok(())
}

fn resolve_create_after_edges(
    raw_edges: &[String],
    specs: &[MemberSpec],
) -> Result<Vec<StackEdge>, GhCliError> {
    let by_pr: BTreeMap<PrNumber, &BranchName> = specs
        .iter()
        .filter_map(|s| s.pr.map(|pr| (pr, &s.branch)))
        .collect();

    let mut edges = Vec::with_capacity(raw_edges.len());
    for raw in raw_edges {
        let Some((child_raw, parent_raw)) = raw.split_once(':') else {
            return Err(GhCliError::Core(CliError::Usage(format!(
                "invalid --after edge '{raw}': expected CHILD:PARENT (PR numbers or branch names)"
            ))));
        };
        let member = resolve_spec_endpoint(child_raw, &by_pr)?;
        let after = resolve_spec_endpoint(parent_raw, &by_pr)?;
        edges.push(StackEdge { after, member });
    }
    Ok(edges)
}

fn resolve_spec_endpoint(
    raw: &str,
    by_pr: &BTreeMap<PrNumber, &BranchName>,
) -> Result<BranchName, GhCliError> {
    if let Ok(pr) = raw.parse::<PrNumber>() {
        return by_pr
            .get(&pr)
            .map(|b| (*b).clone())
            .ok_or(GhCliError::PrNotInBucket(pr));
    }
    Ok(raw.parse::<BranchName>().map_err(CliError::from)?)
}

fn resolve_manifest_refs(
    raw_refs: &[String],
    manifest: &BucketManifest,
) -> Result<Vec<BranchName>, GhCliError> {
    let mut out = Vec::with_capacity(raw_refs.len());
    for raw in raw_refs {
        if let Ok(pr) = raw.parse::<PrNumber>() {
            let member = manifest
                .find_member_by_pr(pr)
                .ok_or(GhCliError::PrNotInBucket(pr))?;
            out.push(member.branch.clone());
        } else {
            out.push(raw.parse::<BranchName>().map_err(CliError::from)?);
        }
    }
    Ok(out)
}

fn format_land_human(plan: &LandPlan) -> String {
    let mode_badge = if plan.dry_run {
        format!(
            "{} {}",
            status_badge("DRY-RUN", Palette::WARN),
            styled_muted("(pass --apply to enqueue Wave 1, or --apply --wave <N>)")
        )
    } else {
        status_badge("APPLIED", Palette::SUCCESS)
    };

    let mut card = Card::new("gh-bucket land")
        .line(styled_kv("mode", &mode_badge))
        .line(styled_kv("repo", &styled_bold(plan.repo.as_str())))
        .line(styled_kv("method", plan.method.flag()));
    if let Some(wave) = plan.selected_wave {
        card = card.line(styled_kv("target", &format!("wave {wave} only")));
    }
    let summary = card
        .line(styled_kv(
            "waves",
            &format!("{} ({} PRs)", plan.waves.len(), plan.total_prs),
        ))
        .render();

    let mut sections = vec![summary];

    if !plan.waves.is_empty() {
        let mut table = Table::new(["Wave", "PRs", "Commands"]).align_col(0, Align::Right);
        for wave in &plan.waves {
            let prs = wave
                .members
                .iter()
                .map(|m| styled_accent(&format!("#{}", m.pr)))
                .collect::<Vec<_>>()
                .join(", ");
            table = table.row([wave.wave.to_string(), prs, wave.commands.join("\n")]);
        }
        sections.push(format!(
            "{}\n{}",
            section_heading("Merge Queue Waves", plan.waves.len()),
            table.render()
        ));
    }

    if !plan.results.is_empty() {
        let mut table = Table::new(["Status", "PR", "Branch", "Detail"]).align_col(1, Align::Right);
        for res in &plan.results {
            let (badge, detail) = if res.enqueued {
                (
                    status_badge("OK", Palette::SUCCESS),
                    styled_muted("enqueued"),
                )
            } else {
                (
                    status_badge("FAIL", Palette::ERROR),
                    res.error.as_deref().unwrap_or("unknown error").to_owned(),
                )
            };
            table = table.row([
                badge,
                styled_accent(&format!("#{}", res.pr)),
                styled_bold(res.branch.as_str()),
                detail,
            ]);
        }
        sections.push(format!(
            "{}\n{}",
            section_heading(
                &format!("Enqueue Results (wave {})", plan.selected_wave.unwrap_or(1)),
                plan.results.len(),
            ),
            table.render()
        ));
    }

    sections.join("\n\n")
}

fn main() -> ExitCode {
    let cli = squelch::parse::<Cli>();
    match run(&cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use git_bucket::git::TempDirGuard;
    use std::process::Command as StdCommand;

    #[test]
    fn gh_create_reports_missing_pr_head_commit_with_fetch_hint()
    -> Result<(), Box<dyn std::error::Error>> {
        let scratch = TempDirGuard::create("gh-missing-commit")?;
        let repo_dir = scratch.path().join("repo");
        fs::create_dir_all(&repo_dir)?;

        let init_out = StdCommand::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .arg("-C")
            .arg(&repo_dir)
            .args(["init", "--initial-branch=main"])
            .output()?;
        assert!(init_out.status.success());

        let commit_out = StdCommand::new("git")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "Test")
            .env("GIT_AUTHOR_EMAIL", "test@example.com")
            .env("GIT_COMMITTER_NAME", "Test")
            .env("GIT_COMMITTER_EMAIL", "test@example.com")
            .arg("-C")
            .arg(&repo_dir)
            .args(["commit", "--allow-empty", "-m", "init"])
            .output()?;
        assert!(commit_out.status.success());

        let prs_file = scratch.path().join("prs.json");
        fs::write(
            &prs_file,
            r#"[
                {
                    "number": 77,
                    "headRefName": "feat/unfetched",
                    "baseRefName": "main",
                    "headRefOid": "cafebabecafebabecafebabecafebabecafebabe"
                }
            ]"#,
        )?;

        let args = GhCreateArgs {
            repo: Some(RepoId::new("acme/app")?),
            repo_dir,
            base: BranchName::new("main")?,
            base_sha: None,
            prs_json: Some(prs_file),
            limit: None,
            prs: Vec::new(),
            stacks: Vec::new(),
            exclude: Vec::new(),
            labels: Vec::new(),
            author: None,
            search: None,
            no_drafts: false,
            after: Vec::new(),
            force: false,
        };

        let Err(err) = run_gh_create(&args, &SquelchArgs::default()) else {
            return Err("expected missing commit error".into());
        };
        let msg = err.to_string();
        assert!(
            msg.contains("PR #77")
                && msg.contains("feat/unfetched")
                && msg.contains("cafebabecafebabecafebabecafebabecafebabe")
                && msg.contains("git fetch origin refs/pull/77/head"),
            "unexpected error message: {msg}"
        );
        Ok(())
    }
}
