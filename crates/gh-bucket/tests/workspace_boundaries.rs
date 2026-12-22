use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
struct CargoMetadata {
    packages: Vec<Package>,
    resolve: Resolve,
    workspace_members: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Package {
    id: String,
    name: String,
    dependencies: Vec<Dependency>,
}

#[derive(Debug, Deserialize)]
struct Dependency {
    name: String,
    kind: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Resolve {
    nodes: Vec<ResolveNode>,
}

#[derive(Debug, Deserialize)]
struct ResolveNode {
    id: String,
    dependencies: Vec<String>,
}

const CORE_ALLOWED_DIRECT_DEPS: [&str; 4] = ["flate2", "serde", "serde_json", "thiserror"];
const GIT_BUCKET_ALLOWED_DIRECT_DEPS: [&str; 6] = [
    "bucket-core",
    "clap",
    "serde",
    "serde_json",
    "squelch",
    "thiserror",
];
const GH_BUCKET_ALLOWED_DIRECT_DEPS: [&str; 7] = [
    "bucket-core",
    "clap",
    "git-bucket",
    "serde",
    "serde_json",
    "squelch",
    "thiserror",
];
const CORE_FORBIDDEN_TRANSITIVE_DEPS: [&str; 14] = [
    "cc",
    "clap",
    "git2",
    "libc",
    "libz-sys",
    "mio",
    "nix",
    "reqwest",
    "rustix",
    "tokio",
    "ureq",
    "walkdir",
    "winapi",
    "windows-sys",
];

fn workspace_root() -> Result<PathBuf, Box<dyn Error>> {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest_dir
        .parent()
        .and_then(|p| p.parent())
        .map(Path::to_path_buf)
        .ok_or_else(|| "could not resolve workspace root from CARGO_MANIFEST_DIR".into())
}

fn load_metadata(root: &Path) -> Result<CargoMetadata, Box<dyn Error>> {
    let workspace_manifest = root.join("Cargo.toml");
    let output = Command::new("cargo")
        .args(["metadata", "--format-version", "1", "--manifest-path"])
        .arg(&workspace_manifest)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!("cargo metadata failed: {stderr}").into());
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn direct_normal_deps(pkg: &Package) -> BTreeSet<String> {
    pkg.dependencies
        .iter()
        .filter(|dep| dep.kind.is_none())
        .map(|dep| dep.name.clone())
        .collect()
}

fn collect_transitive_names(
    root_id: &str,
    nodes_by_id: &BTreeMap<&str, &ResolveNode>,
    name_by_id: &BTreeMap<&str, &str>,
) -> BTreeSet<String> {
    let mut visited = BTreeSet::new();
    let mut names = BTreeSet::new();
    let mut stack = vec![root_id];

    while let Some(id) = stack.pop() {
        if !visited.insert(id) {
            continue;
        }
        if let Some(&name) = name_by_id.get(id)
            && id != root_id
        {
            names.insert(name.to_string());
        }
        if let Some(node) = nodes_by_id.get(id) {
            for dep_id in &node.dependencies {
                stack.push(dep_id.as_str());
            }
        }
    }
    names
}

fn assert_no_gh_invocations(src_dir: &Path) -> Result<(), Box<dyn Error>> {
    for entry in fs::read_dir(src_dir)? {
        let path = entry?.path();
        if path.is_dir() {
            assert_no_gh_invocations(&path)?;
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            let content = fs::read_to_string(&path)?;
            assert!(
                !content.contains("Command::new(\"gh\")"),
                "{} must remain pure Git with zero gh CLI invocations",
                path.display()
            );
        }
    }
    Ok(())
}

#[test]
fn workspace_obeys_three_crate_layered_dag_boundaries() -> Result<(), Box<dyn Error>> {
    let root = workspace_root()?;
    let metadata = load_metadata(&root)?;

    let workspace_set: BTreeSet<&str> = metadata
        .workspace_members
        .iter()
        .map(String::as_str)
        .collect();
    let mut workspace_names = BTreeSet::new();
    let mut pkg_by_name: BTreeMap<&str, &Package> = BTreeMap::new();
    let mut name_by_id: BTreeMap<&str, &str> = BTreeMap::new();

    for pkg in &metadata.packages {
        name_by_id.insert(pkg.id.as_str(), pkg.name.as_str());
        if workspace_set.contains(pkg.id.as_str()) {
            workspace_names.insert(pkg.name.as_str());
            pkg_by_name.insert(pkg.name.as_str(), pkg);
        }
    }

    assert_eq!(
        workspace_names,
        BTreeSet::from(["bucket-core", "git-bucket", "gh-bucket"]),
        "workspace must stay strictly a 3-crate layered architecture (bucket-core -> git-bucket -> gh-bucket)"
    );

    let nodes_by_id: BTreeMap<&str, &ResolveNode> = metadata
        .resolve
        .nodes
        .iter()
        .map(|n| (n.id.as_str(), n))
        .collect();

    // 1. bucket-core: pure Sans-I/O, zero OS/CLI/GitHub deps.
    let core_pkg = pkg_by_name
        .get("bucket-core")
        .copied()
        .ok_or("missing bucket-core package")?;
    let core_allowed: BTreeSet<String> = CORE_ALLOWED_DIRECT_DEPS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let core_direct = direct_normal_deps(core_pkg);
    assert!(
        core_direct.is_subset(&core_allowed),
        "bucket-core has disallowed direct deps: {:?}",
        core_direct.difference(&core_allowed).collect::<Vec<_>>()
    );
    let core_transitive = collect_transitive_names(&core_pkg.id, &nodes_by_id, &name_by_id);
    for forbidden in CORE_FORBIDDEN_TRANSITIVE_DEPS {
        assert!(
            !core_transitive.contains(forbidden),
            "bucket-core must remain pure Sans-I/O, found forbidden transitive dep '{forbidden}'"
        );
    }
    assert!(!core_transitive.contains("git-bucket"));
    assert!(!core_transitive.contains("gh-bucket"));

    // 2. git-bucket: pure Git CLI+lib, depends on bucket-core, zero gh-bucket / zero gh CLI.
    let git_pkg = pkg_by_name
        .get("git-bucket")
        .copied()
        .ok_or("missing git-bucket package")?;
    let git_allowed: BTreeSet<String> = GIT_BUCKET_ALLOWED_DIRECT_DEPS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let git_direct = direct_normal_deps(git_pkg);
    assert!(
        git_direct.is_subset(&git_allowed),
        "git-bucket has disallowed direct deps: {:?}",
        git_direct.difference(&git_allowed).collect::<Vec<_>>()
    );
    assert!(git_direct.contains("bucket-core"));
    assert!(!git_direct.contains("gh-bucket"));
    assert_no_gh_invocations(&root.join("crates/bucket-core/src"))?;
    assert_no_gh_invocations(&root.join("crates/git-bucket/src"))?;

    // 3. gh-bucket: thin GitHub CLI extension depending on bucket-core + git-bucket.
    let gh_pkg = pkg_by_name
        .get("gh-bucket")
        .copied()
        .ok_or("missing gh-bucket package")?;
    let gh_allowed: BTreeSet<String> = GH_BUCKET_ALLOWED_DIRECT_DEPS
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    let gh_direct = direct_normal_deps(gh_pkg);
    assert!(
        gh_direct.is_subset(&gh_allowed),
        "gh-bucket has disallowed direct deps: {:?}",
        gh_direct.difference(&gh_allowed).collect::<Vec<_>>()
    );
    assert!(gh_direct.contains("bucket-core"));
    assert!(gh_direct.contains("git-bucket"));

    Ok(())
}
