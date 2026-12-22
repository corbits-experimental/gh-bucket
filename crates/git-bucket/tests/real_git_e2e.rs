use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use git_bucket::git::TempDirGuard;
use serde_json::Value;

const SCRUBBED_ENV: [(&str, &str); 7] = [
    ("GH_CONFIG_DIR", "/nonexistent"),
    ("GH_TOKEN", ""),
    ("GITHUB_TOKEN", ""),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_SSH_COMMAND", "false"),
    ("GIT_TERMINAL_PROMPT", "0"),
];

const GIT_ENV: [(&str, &str); 6] = [
    ("GIT_AUTHOR_NAME", "Test User"),
    ("GIT_AUTHOR_EMAIL", "test@example.com"),
    ("GIT_COMMITTER_NAME", "Test User"),
    ("GIT_COMMITTER_EMAIL", "test@example.com"),
    ("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z"),
    ("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z"),
];

fn run_git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    for (k, v) in SCRUBBED_ENV {
        cmd.env(k, v);
    }
    for (k, v) in GIT_ENV {
        cmd.env(k, v);
    }
    let output = cmd.output()?;
    if !output.status.success() {
        return Err(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?.trim().to_string())
}

fn run_bucket(args: &[&str]) -> Result<Output, Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_git-bucket");
    let mut cmd = Command::new(bin);
    cmd.args(args);
    for (k, v) in SCRUBBED_ENV {
        cmd.env(k, v);
    }
    Ok(cmd.output()?)
}

fn count_commit_objects(bare_dir: &Path) -> Result<usize, Box<dyn Error>> {
    let out = run_git(
        bare_dir,
        &[
            "cat-file",
            "--batch-check=%(objecttype)",
            "--batch-all-objects",
        ],
    )?;
    Ok(out.lines().filter(|line| *line == "commit").count())
}

fn commit_branch(
    work: &Path,
    branch: &str,
    from: &str,
    files: &[(&str, &str)],
) -> Result<(), Box<dyn Error>> {
    run_git(work, &["checkout", "-B", branch, from])?;
    for (name, content) in files {
        fs::write(work.join(name), content)?;
    }
    run_git(work, &["add", "-A"])?;
    run_git(work, &["commit", "-m", &format!("commit on {branch}")])?;
    run_git(work, &["push", "origin", branch])?;
    Ok(())
}

fn setup_test_bare_repo(scratch: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let bare = scratch.join("repo.git");
    let work = scratch.join("work");
    fs::create_dir_all(&bare)?;
    fs::create_dir_all(&work)?;

    run_git(&bare, &["init", "--bare", "--initial-branch=main"])?;
    run_git(&work, &["init", "--initial-branch=main"])?;
    run_git(
        &work,
        &[
            "remote",
            "add",
            "origin",
            bare.to_str().ok_or("non-utf8 path")?,
        ],
    )?;

    fs::write(work.join("base.txt"), "base line\n")?;
    fs::write(work.join("shared.txt"), "line1\nline2\n")?;
    run_git(&work, &["add", "-A"])?;
    run_git(&work, &["commit", "-m", "initial"])?;
    run_git(&work, &["push", "-u", "origin", "main"])?;

    commit_branch(
        &work,
        "feat/alpha",
        "main",
        &[
            ("alpha.txt", "alpha\n"),
            ("shared.txt", "alpha edit\nline2\n"),
        ],
    )?;
    commit_branch(&work, "feat/beta", "main", &[("beta.txt", "beta\n")])?;
    commit_branch(
        &work,
        "feat/beta-child",
        "feat/beta",
        &[("beta_child.txt", "beta child\n")],
    )?;
    commit_branch(&work, "feat/gamma", "main", &[("gamma.txt", "gamma\n")])?;
    commit_branch(
        &work,
        "feat/conflict",
        "main",
        &[("shared.txt", "conflicting edit\nline2\n")],
    )?;
    commit_branch(&work, "feat/extra", "main", &[("extra.txt", "extra\n")])?;
    Ok(bare)
}

fn verify_checkout_and_mutations(
    bare: &Path,
    bare_str: &str,
    scratch: &Path,
    token: &str,
    expected_tree: &str,
) -> Result<(), Box<dyn Error>> {
    let commits_before_checkout = count_commit_objects(bare)?;
    let checkout_dir = scratch.join("checkout");
    let checkout_str = checkout_dir.to_str().ok_or("non-utf8 checkout path")?;
    let co_out = run_bucket(&[
        "checkout",
        token,
        "--repo-dir",
        bare_str,
        "--out",
        checkout_str,
        "--json",
    ])?;
    assert!(
        co_out.status.success(),
        "checkout failed: {}",
        String::from_utf8_lossy(&co_out.stderr)
    );
    let co_json: Value = serde_json::from_slice(&co_out.stdout)?;
    assert_eq!(
        co_json.pointer("/verified").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        co_json.pointer("/disk_tree_sha").and_then(Value::as_str),
        Some(expected_tree)
    );
    assert!(checkout_dir.join("alpha.txt").exists());
    assert!(checkout_dir.join("beta_child.txt").exists());
    assert!(checkout_dir.join("gamma.txt").exists());
    assert_eq!(
        count_commit_objects(bare)?,
        commits_before_checkout,
        "checkout must write zero orphan commit objects"
    );

    let co_again = run_bucket(&[
        "checkout",
        token,
        "--repo-dir",
        bare_str,
        "--out",
        checkout_str,
    ])?;
    assert!(
        !co_again.status.success(),
        "checkout must refuse non-empty output directory"
    );

    let add_out = run_bucket(&[
        "add",
        "--token",
        token,
        "--branch",
        "feat/extra",
        "--repo-dir",
        bare_str,
        "--json",
    ])?;
    assert!(
        add_out.status.success(),
        "add failed: {}",
        String::from_utf8_lossy(&add_out.stderr)
    );
    let added: Value = serde_json::from_slice(&add_out.stdout)?;
    assert_eq!(
        added.pointer("/member_count").and_then(Value::as_u64),
        Some(5)
    );
    let added_token = added
        .pointer("/token")
        .and_then(Value::as_str)
        .ok_or("missing token in add output")?;

    let drop_out = run_bucket(&[
        "drop",
        "--token",
        added_token,
        "--branch",
        "feat/beta",
        "--repo-dir",
        bare_str,
        "--json",
    ])?;
    assert!(
        drop_out.status.success(),
        "drop failed: {}",
        String::from_utf8_lossy(&drop_out.stderr)
    );
    let dropped: Value = serde_json::from_slice(&drop_out.stdout)?;
    assert_eq!(
        dropped.pointer("/member_count").and_then(Value::as_u64),
        Some(3)
    );
    assert_eq!(
        dropped
            .pointer("/cascade_dropped/0")
            .and_then(Value::as_str),
        Some("feat/beta-child")
    );
    Ok(())
}

fn verify_bisect_culprit_and_interacting_pair(
    bare: &Path,
    bare_str: &str,
    token: &str,
) -> Result<(), Box<dyn Error>> {
    let commits_before_bisect = count_commit_objects(bare)?;
    let bisect_culprit = run_bucket(&[
        "check",
        token,
        "--repo-dir",
        bare_str,
        "--cmd",
        "test ! -f gamma.txt",
        "--bisect",
        "--json",
    ])?;
    assert!(
        !bisect_culprit.status.success(),
        "check --cmd --bisect MUST exit non-zero when --cmd fails"
    );
    let culprit_json: Value = serde_json::from_slice(&bisect_culprit.stdout)?;
    assert_eq!(
        culprit_json
            .pointer("/bisect_verdict/verdict")
            .and_then(Value::as_str),
        Some("culprit")
    );
    assert_eq!(
        culprit_json
            .pointer("/bisect_verdict/member")
            .and_then(Value::as_str),
        Some("feat/gamma")
    );
    assert_eq!(
        count_commit_objects(bare)?,
        commits_before_bisect,
        "check --bisect must write zero orphan commit objects"
    );

    let bisect_pair = run_bucket(&[
        "check",
        token,
        "--repo-dir",
        bare_str,
        "--cmd",
        "if [ -f alpha.txt ] && [ -f gamma.txt ]; then exit 1; fi",
        "--bisect",
        "--json",
    ])?;
    assert!(
        !bisect_pair.status.success(),
        "check --cmd --bisect MUST exit non-zero on interacting pair failure"
    );
    let pair_json: Value = serde_json::from_slice(&bisect_pair.stdout)?;
    assert_eq!(
        pair_json
            .pointer("/bisect_verdict/verdict")
            .and_then(Value::as_str),
        Some("interacting_pair")
    );
    assert_eq!(
        pair_json
            .pointer("/bisect_verdict/member_a")
            .and_then(Value::as_str),
        Some("feat/alpha")
    );
    assert_eq!(
        pair_json
            .pointer("/bisect_verdict/member_b")
            .and_then(Value::as_str),
        Some("feat/gamma")
    );
    Ok(())
}

fn verify_fail_closed_create(bare_str: &str) -> Result<(), Box<dyn Error>> {
    let fail_closed_out = run_bucket(&[
        "create",
        "--repo-dir",
        bare_str,
        "--base",
        "main",
        "--branches",
        "feat/alpha,feat/beta,feat/beta-child,feat/gamma,feat/conflict",
        "--after",
        "feat/beta-child:feat/beta",
        "--json",
    ])?;
    assert!(
        !fail_closed_out.status.success(),
        "create without --force MUST fail closed when conflicts exist"
    );
    let fail_closed: Value = serde_json::from_slice(&fail_closed_out.stdout)?;
    assert_eq!(
        fail_closed.pointer("/composable").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        fail_closed.pointer("/forced").and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        fail_closed
            .pointer("/stack_suggestions/0/member")
            .and_then(Value::as_str),
        Some("feat/conflict")
    );
    assert!(
        fail_closed
            .pointer("/stack_suggestions/0/suggested_command")
            .and_then(Value::as_str)
            .is_some_and(|cmd| cmd.contains("feat/conflict:feat/alpha")),
        "expected stack suggestion referencing feat/conflict:feat/alpha"
    );
    Ok(())
}

#[test]
fn real_git_end_to_end_lifecycle_and_bisect() -> Result<(), Box<dyn Error>> {
    let scratch = TempDirGuard::create("e2e")?;
    let bare = setup_test_bare_repo(scratch.path())?;
    let bare_str = bare.to_str().ok_or("non-utf8 bare path")?;

    verify_fail_closed_create(bare_str)?;

    // With --force, create exits 0 and emits the clean subset token.
    let create_out = run_bucket(&[
        "create",
        "--repo-dir",
        bare_str,
        "--base",
        "main",
        "--branches",
        "feat/alpha,feat/beta,feat/beta-child,feat/gamma,feat/conflict",
        "--after",
        "feat/beta-child:feat/beta",
        "--force",
        "--json",
    ])?;
    assert!(
        create_out.status.success(),
        "create --force failed: {}",
        String::from_utf8_lossy(&create_out.stderr)
    );
    let created: Value = serde_json::from_slice(&create_out.stdout)?;
    assert_eq!(
        created.pointer("/forced").and_then(Value::as_bool),
        Some(true)
    );
    let token = created
        .pointer("/token")
        .and_then(Value::as_str)
        .ok_or("missing token in create output")?;
    let expected_tree = created
        .pointer("/tree_sha")
        .and_then(Value::as_str)
        .ok_or("missing tree_sha in create output")?;
    assert!(token.starts_with("gb1_"));
    assert_eq!(
        created.pointer("/clean_members").and_then(Value::as_u64),
        Some(4)
    );
    assert_eq!(
        created.pointer("/conflict_count").and_then(Value::as_u64),
        Some(1)
    );
    assert_eq!(
        created
            .pointer("/order_proof/identical")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        created
            .pointer("/conflicts/0/branch")
            .and_then(Value::as_str),
        Some("feat/conflict")
    );
    assert_eq!(
        created
            .pointer("/conflicts/0/attributions/0/partner/value")
            .and_then(Value::as_str),
        Some("feat/alpha")
    );

    let inspect_out = run_bucket(&["inspect", token, "--json"])?;
    assert!(inspect_out.status.success());
    let inspected: Value = serde_json::from_slice(&inspect_out.stdout)?;
    assert_eq!(
        inspected
            .pointer("/manifest/tree_sha")
            .and_then(Value::as_str),
        Some(expected_tree)
    );

    verify_checkout_and_mutations(&bare, bare_str, scratch.path(), token, expected_tree)?;
    verify_bisect_culprit_and_interacting_pair(&bare, bare_str, token)?;
    Ok(())
}

fn run_bucket_with_extra_env(
    args: &[&str],
    extra_env: &[(&str, &str)],
) -> Result<Output, Box<dyn Error>> {
    let bin = env!("CARGO_BIN_EXE_git-bucket");
    let mut cmd = Command::new(bin);
    cmd.args(args);
    for (k, v) in SCRUBBED_ENV {
        cmd.env(k, v);
    }
    for &(k, v) in extra_env {
        cmd.env(k, v);
    }
    Ok(cmd.output()?)
}

fn create_token_for_branches(repo_dir: &str, branches: &str) -> Result<String, Box<dyn Error>> {
    let out = run_bucket(&[
        "create",
        "--repo-dir",
        repo_dir,
        "--base",
        "main",
        "--branches",
        branches,
        "--json",
    ])?;
    assert!(
        out.status.success(),
        "create failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout)?;
    json.pointer("/token")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| "missing token in create output".into())
}

fn commit_local_branch(
    work: &Path,
    branch: &str,
    from: &str,
    file: &str,
    content: &str,
) -> Result<String, Box<dyn Error>> {
    run_git(work, &["checkout", "-B", branch, from])?;
    fs::write(work.join(file), content)?;
    run_git(work, &["add", "-A"])?;
    run_git(work, &["commit", "-m", &format!("commit on {branch}")])?;
    run_git(work, &["rev-parse", "HEAD"])
}

fn verify_push_refuses_unfetched_remote(
    scratch: &Path,
    remote_bare: &Path,
    remote_str: &str,
    work: &Path,
    work_str: &str,
) -> Result<(), Box<dyn Error>> {
    let peer = scratch.join("peer");
    run_git(
        scratch,
        &["clone", remote_str, peer.to_str().ok_or("non-utf8 peer")?],
    )?;
    let peer_sha = commit_local_branch(&peer, "feat/unfetched", "main", "peer.txt", "from peer\n")?;
    run_git(&peer, &["push", "origin", "feat/unfetched"])?;

    let _ = commit_local_branch(work, "feat/unfetched", "main", "local.txt", "from local\n")?;
    let token_unfetched = create_token_for_branches(work_str, "feat/unfetched")?;
    let push_clobber = run_bucket(&[
        "push",
        &token_unfetched,
        "--remote",
        "origin",
        "--repo-dir",
        work_str,
        "--apply",
    ])?;
    assert!(
        !push_clobber.status.success(),
        "push --apply MUST refuse to clobber un-fetched remote branch"
    );
    assert_eq!(
        run_git(remote_bare, &["rev-parse", "refs/heads/feat/unfetched"])?,
        peer_sha,
        "remote branch must remain untouched at peer commit"
    );
    Ok(())
}

#[test]
fn real_git_push_apply_creates_updates_and_refuses_unfetched_remote_clobber()
-> Result<(), Box<dyn Error>> {
    let scratch = TempDirGuard::create("e2e-push")?;
    let remote_bare = scratch.path().join("remote.git");
    let work = scratch.path().join("work");
    fs::create_dir_all(&remote_bare)?;
    fs::create_dir_all(&work)?;

    run_git(&remote_bare, &["init", "--bare", "--initial-branch=main"])?;
    let remote_str = remote_bare.to_str().ok_or("non-utf8 remote path")?;
    run_git(&work, &["init", "--initial-branch=main"])?;
    run_git(&work, &["remote", "add", "origin", remote_str])?;
    fs::write(work.join("base.txt"), "base\n")?;
    run_git(&work, &["add", "-A"])?;
    run_git(&work, &["commit", "-m", "initial"])?;
    run_git(&work, &["push", "-u", "origin", "main"])?;

    // 1. Create two brand-new local branches (never pushed to origin yet).
    let alpha_v1 = commit_local_branch(&work, "feat/new-a", "main", "a.txt", "a1\n")?;
    let beta_v1 = commit_local_branch(&work, "feat/new-b", "main", "b.txt", "b1\n")?;

    let work_str = work.to_str().ok_or("non-utf8 work path")?;
    let token_v1 = create_token_for_branches(work_str, "feat/new-a,feat/new-b")?;

    let push_new = run_bucket(&[
        "push",
        &token_v1,
        "--remote",
        "origin",
        "--repo-dir",
        work_str,
        "--apply",
        "--json",
    ])?;
    assert!(
        push_new.status.success(),
        "brand-new branch push --apply failed: {}",
        String::from_utf8_lossy(&push_new.stderr)
    );
    assert_eq!(
        run_git(&remote_bare, &["rev-parse", "refs/heads/feat/new-a"])?,
        alpha_v1
    );
    assert_eq!(
        run_git(&remote_bare, &["rev-parse", "refs/heads/feat/new-b"])?,
        beta_v1
    );

    // 2. Update an existing pushed branch (feat/new-a) and push --apply again.
    let alpha_v2 = commit_local_branch(&work, "feat/new-a", "feat/new-a", "a.txt", "a2\n")?;
    let token_v2 = create_token_for_branches(work_str, "feat/new-a,feat/new-b")?;
    let push_update = run_bucket(&[
        "push",
        &token_v2,
        "--remote",
        "origin",
        "--repo-dir",
        work_str,
        "--apply",
        "--json",
    ])?;
    assert!(
        push_update.status.success(),
        "existing branch update push --apply failed: {}",
        String::from_utf8_lossy(&push_update.stderr)
    );
    assert_eq!(
        run_git(&remote_bare, &["rev-parse", "refs/heads/feat/new-a"])?,
        alpha_v2
    );

    // 3. Refuse to clobber an un-fetched remote branch.
    verify_push_refuses_unfetched_remote(scratch.path(), &remote_bare, remote_str, &work, work_str)
}

fn setup_submodule_and_ambiguous_tag_repo(scratch: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let subwork = scratch.join("subwork");
    let repo = scratch.join("repo");
    fs::create_dir_all(&subwork)?;
    fs::create_dir_all(&repo)?;

    run_git(&subwork, &["init", "--initial-branch=main"])?;
    run_git(&subwork, &["commit", "--allow-empty", "-m", "sub init"])?;
    let sub_sha = run_git(&subwork, &["rev-parse", "HEAD"])?;

    run_git(&repo, &["init", "--initial-branch=main"])?;
    fs::write(repo.join("base.txt"), "base\n")?;
    run_git(&repo, &["add", "-A"])?;
    run_git(
        &repo,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{sub_sha},libs/submod"),
        ],
    )?;
    run_git(&repo, &["commit", "-m", "base with submodule"])?;

    run_git(&repo, &["checkout", "-B", "feat/sub", "main"])?;
    fs::write(repo.join("feature.txt"), "feature\n")?;
    run_git(&repo, &["add", "feature.txt"])?;
    run_git(&repo, &["commit", "-m", "add feature"])?;
    // Create a tag with the exact same name as the branch to test %(refname:lstrip=2).
    run_git(&repo, &["tag", "feat/sub"])?;
    Ok(repo)
}

#[test]
fn real_git_checkout_handles_submodules_hook_env_and_ambiguous_tags() -> Result<(), Box<dyn Error>>
{
    let scratch = TempDirGuard::create("e2e-submod")?;
    let repo = setup_submodule_and_ambiguous_tag_repo(scratch.path())?;
    let repo_str = repo.to_str().ok_or("non-utf8 repo path")?;
    let hook_env = [
        ("GIT_DIR", "/nonexistent/git-dir"),
        ("GIT_WORK_TREE", "/nonexistent/work-tree"),
        ("GIT_INDEX_FILE", "/nonexistent/index"),
    ];

    let create_out = run_bucket_with_extra_env(
        &["create", "--repo-dir", repo_str, "--base", "main", "--json"],
        &hook_env,
    )?;
    assert!(
        create_out.status.success(),
        "create under hook env failed: {}",
        String::from_utf8_lossy(&create_out.stderr)
    );
    let created: Value = serde_json::from_slice(&create_out.stdout)?;
    assert_eq!(
        created
            .pointer("/manifest/members/0/branch")
            .and_then(Value::as_str),
        Some("feat/sub"),
        "ambiguous tag must not turn branch name into heads/feat/sub"
    );
    let token = created
        .pointer("/token")
        .and_then(Value::as_str)
        .ok_or("missing token")?;

    // Checkout into a pre-existing empty directory must verify cleanly with submodules.
    let preexisting_out = scratch.path().join("preexisting-empty");
    fs::create_dir_all(&preexisting_out)?;
    let out_str = preexisting_out.to_str().ok_or("non-utf8 out path")?;
    let co_out = run_bucket_with_extra_env(
        &[
            "checkout",
            token,
            "--repo-dir",
            repo_str,
            "--out",
            out_str,
            "--json",
        ],
        &hook_env,
    )?;
    assert!(
        co_out.status.success(),
        "submodule checkout failed: {}",
        String::from_utf8_lossy(&co_out.stderr)
    );
    assert!(preexisting_out.join("feature.txt").exists());
    assert!(preexisting_out.join("libs/submod").is_dir());

    // Pre-fold commit verification fails with actionable `git fetch origin refs/pull/42/head`.
    let missing_specs = scratch.path().join("missing_specs.json");
    fs::write(
        &missing_specs,
        r#"[
            {
                "branch": "feat/unfetched-pr",
                "head_sha": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                "base_branch": "main",
                "pr": 42
            }
        ]"#,
    )?;
    let missing_out = run_bucket(&[
        "create",
        "--repo-dir",
        repo_str,
        "--base",
        "main",
        "--specs-json",
        missing_specs.to_str().ok_or("non-utf8 specs path")?,
    ])?;
    assert!(!missing_out.status.success());
    let stderr = String::from_utf8_lossy(&missing_out.stderr);
    assert!(
        stderr.contains("PR #42")
            && stderr.contains("feat/unfetched-pr")
            && stderr.contains("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef")
            && stderr.contains("git fetch origin refs/pull/42/head"),
        "expected actionable fetch hint in stderr, got: {stderr}"
    );
    Ok(())
}
