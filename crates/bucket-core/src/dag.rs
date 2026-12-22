use std::collections::{BTreeMap, BTreeSet};

use thiserror::Error;

use crate::types::{BranchName, MemberSpec, StackEdge};

/// Errors produced by DAG validation and topological planning.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DagError {
    #[error("dependency cycle detected: {}", format_cycle_path(.path))]
    CycleDetected { path: Vec<BranchName> },

    #[error("branch '{0}' cannot depend on itself")]
    SelfDependency(BranchName),

    #[error(
        "edge '{}' -> '{}' references branch '{}' which is not in the bucket",
        .edge.after,
        .edge.member,
        .missing
    )]
    UnknownMember {
        missing: BranchName,
        edge: StackEdge,
    },
}

/// Tie-breaking rule used during Kahn topological sorting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopoStrategy {
    /// Prioritizes roots with the largest deduplicated transitive stack first, then lexicographically smallest branch.
    LargestSubtree,
    /// Always picks the lexicographically smallest ready branch next.
    ForwardMinBranch,
    /// Always picks the lexicographically largest ready branch next.
    ReverseMaxBranch,
}

/// Summary of mini-stack edges detected from member base branch names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EdgeDetection {
    pub edges: Vec<StackEdge>,
    pub base_targeting: usize,
    pub stacked: usize,
    pub external_base: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisitColor {
    Visiting,
    Visited,
}

/// Detects stacked branch dependencies by matching each member's `base_branch` against other members' `branch`.
#[must_use]
pub fn detect_edges(members: &[MemberSpec], base_branch: &BranchName) -> EdgeDetection {
    let head_branches: BTreeSet<&str> = members.iter().map(|m| m.branch.as_str()).collect();
    let mut sorted_refs: Vec<&MemberSpec> = members.iter().collect();
    sorted_refs.sort_by(|a, b| a.branch.cmp(&b.branch));

    let mut edges = BTreeSet::new();
    let mut base_targeting = 0usize;
    let mut stacked = 0usize;
    let mut external_base = 0usize;

    for spec in &sorted_refs {
        let Some(base) = spec.base_branch.as_ref() else {
            base_targeting += 1;
            continue;
        };
        if base == base_branch {
            base_targeting += 1;
        } else if head_branches.contains(base.as_str()) {
            if base == &spec.branch {
                external_base += 1;
            } else {
                stacked += 1;
                edges.insert(StackEdge {
                    after: base.clone(),
                    member: spec.branch.clone(),
                });
            }
        } else {
            external_base += 1;
        }
    }

    EdgeDetection {
        edges: edges.into_iter().collect(),
        base_targeting,
        stacked,
        external_base,
    }
}

/// Verifies that all edges reference known members and contain no cycles.
///
/// # Errors
/// Returns [`DagError::SelfDependency`], [`DagError::UnknownMember`], or [`DagError::CycleDetected`]
/// with the exact closed cycle path.
pub fn validate_acyclic(members: &[BranchName], edges: &[StackEdge]) -> Result<(), DagError> {
    let member_set: BTreeSet<&BranchName> = members.iter().collect();
    let mut adj: BTreeMap<&BranchName, Vec<&BranchName>> = BTreeMap::new();

    for edge in edges {
        if edge.after == edge.member {
            return Err(DagError::SelfDependency(edge.member.clone()));
        }
        if !member_set.contains(&edge.after) {
            return Err(DagError::UnknownMember {
                missing: edge.after.clone(),
                edge: edge.clone(),
            });
        }
        if !member_set.contains(&edge.member) {
            return Err(DagError::UnknownMember {
                missing: edge.member.clone(),
                edge: edge.clone(),
            });
        }
        adj.entry(&edge.after).or_default().push(&edge.member);
    }
    for children in adj.values_mut() {
        children.sort_unstable();
        children.dedup();
    }

    let mut colors: BTreeMap<&BranchName, VisitColor> = BTreeMap::new();
    let mut stack: Vec<&BranchName> = Vec::new();
    for &node in &member_set {
        if !colors.contains_key(node) {
            dfs_find_cycle(node, &adj, &mut colors, &mut stack)?;
        }
    }
    Ok(())
}

/// Computes a deterministic topological order of `members` respecting `edges`.
///
/// # Errors
/// Returns [`DagError`] if edges are invalid or contain a cycle.
pub fn topological_order(
    members: &[BranchName],
    edges: &[StackEdge],
    strategy: TopoStrategy,
) -> Result<Vec<BranchName>, DagError> {
    validate_acyclic(members, edges)?;

    let unique_members: BTreeSet<BranchName> = members.iter().cloned().collect();
    let mut in_degree: BTreeMap<BranchName, usize> = unique_members
        .iter()
        .cloned()
        .map(|branch| (branch, 0usize))
        .collect();
    let mut children: BTreeMap<BranchName, Vec<BranchName>> = BTreeMap::new();

    let unique_edges: BTreeSet<StackEdge> = edges.iter().cloned().collect();
    for edge in unique_edges {
        children
            .entry(edge.after)
            .or_default()
            .push(edge.member.clone());
        if let Some(deg) = in_degree.get_mut(&edge.member) {
            *deg += 1;
        }
    }

    let sizes = if strategy == TopoStrategy::LargestSubtree {
        compute_subtree_sizes(&unique_members, &children)
    } else {
        BTreeMap::new()
    };

    let mut ready: BTreeSet<BranchName> = in_degree
        .iter()
        .filter_map(
            |(branch, &deg)| {
                if deg == 0 { Some(branch.clone()) } else { None }
            },
        )
        .collect();

    let mut ordered = Vec::with_capacity(unique_members.len());
    while let Some(next) = pop_next_ready(&mut ready, &sizes, strategy) {
        if let Some(kids) = children.get(&next) {
            for kid in kids {
                if let Some(deg) = in_degree.get_mut(kid) {
                    *deg = deg.saturating_sub(1);
                    if *deg == 0 {
                        ready.insert(kid.clone());
                    }
                }
            }
        }
        ordered.push(next);
    }

    Ok(ordered)
}

/// Returns `(forward_min_branch, reverse_max_branch)` topological orderings for order-independence proofs.
///
/// # Errors
/// Returns [`DagError`] if edges are invalid or contain a cycle.
pub fn dual_orders(
    members: &[BranchName],
    edges: &[StackEdge],
) -> Result<(Vec<BranchName>, Vec<BranchName>), DagError> {
    let forward = topological_order(members, edges, TopoStrategy::ForwardMinBranch)?;
    let reverse = topological_order(members, edges, TopoStrategy::ReverseMaxBranch)?;
    Ok((forward, reverse))
}

/// Groups members into parallel topological waves for Merge Queue landing.
///
/// # Errors
/// Returns [`DagError`] if edges are invalid or contain a cycle.
pub fn topological_waves(
    members: &[BranchName],
    edges: &[StackEdge],
) -> Result<Vec<Vec<BranchName>>, DagError> {
    validate_acyclic(members, edges)?;

    let unique_members: BTreeSet<BranchName> = members.iter().cloned().collect();
    let mut in_degree: BTreeMap<BranchName, usize> = unique_members
        .iter()
        .cloned()
        .map(|branch| (branch, 0usize))
        .collect();
    let mut children: BTreeMap<BranchName, Vec<BranchName>> = BTreeMap::new();

    for edge in edges.iter().cloned().collect::<BTreeSet<_>>() {
        children
            .entry(edge.after)
            .or_default()
            .push(edge.member.clone());
        if let Some(deg) = in_degree.get_mut(&edge.member) {
            *deg += 1;
        }
    }

    let mut current: Vec<BranchName> = in_degree
        .iter()
        .filter_map(
            |(branch, &deg)| {
                if deg == 0 { Some(branch.clone()) } else { None }
            },
        )
        .collect();
    let mut waves = Vec::new();

    while !current.is_empty() {
        let mut next_wave = BTreeSet::new();
        for branch in &current {
            if let Some(kids) = children.get(branch) {
                for kid in kids {
                    if let Some(deg) = in_degree.get_mut(kid) {
                        *deg = deg.saturating_sub(1);
                        if *deg == 0 {
                            next_wave.insert(kid.clone());
                        }
                    }
                }
            }
        }
        waves.push(current);
        current = next_wave.into_iter().collect();
    }

    Ok(waves)
}

/// Returns all transitive ancestors of `target` in topological order.
#[must_use]
pub fn ancestors_ordered(target: &BranchName, edges: &[StackEdge]) -> Vec<BranchName> {
    let mut parents_of: BTreeMap<&BranchName, Vec<&BranchName>> = BTreeMap::new();
    for edge in edges {
        parents_of
            .entry(&edge.member)
            .or_default()
            .push(&edge.after);
    }

    let mut collected: BTreeSet<BranchName> = BTreeSet::new();
    let mut queue: Vec<&BranchName> = vec![target];
    while let Some(node) = queue.pop() {
        if let Some(parents) = parents_of.get(node) {
            for &parent in parents {
                if collected.insert(parent.clone()) {
                    queue.push(parent);
                }
            }
        }
    }

    if collected.is_empty() {
        return Vec::new();
    }

    let sub_members: Vec<BranchName> = collected.iter().cloned().collect();
    let sub_edges: Vec<StackEdge> = edges
        .iter()
        .filter(|e| collected.contains(&e.after) && collected.contains(&e.member))
        .cloned()
        .collect();
    topological_order(&sub_members, &sub_edges, TopoStrategy::ForwardMinBranch)
        .unwrap_or(sub_members)
}

/// Returns all transitive descendants of `root` (excluding `root` itself).
#[must_use]
pub fn descendants(root: &BranchName, edges: &[StackEdge]) -> BTreeSet<BranchName> {
    let mut children_of: BTreeMap<&BranchName, Vec<&BranchName>> = BTreeMap::new();
    for edge in edges {
        children_of
            .entry(&edge.after)
            .or_default()
            .push(&edge.member);
    }

    let mut result = BTreeSet::new();
    let mut queue = vec![root];
    while let Some(node) = queue.pop() {
        if let Some(kids) = children_of.get(node) {
            for &kid in kids {
                if result.insert(kid.clone()) {
                    queue.push(kid);
                }
            }
        }
    }
    result
}

fn dfs_find_cycle<'a>(
    node: &'a BranchName,
    adj: &BTreeMap<&'a BranchName, Vec<&'a BranchName>>,
    colors: &mut BTreeMap<&'a BranchName, VisitColor>,
    stack: &mut Vec<&'a BranchName>,
) -> Result<(), DagError> {
    colors.insert(node, VisitColor::Visiting);
    stack.push(node);

    if let Some(neighbors) = adj.get(node) {
        for &next in neighbors {
            match colors.get(next) {
                Some(VisitColor::Visiting) => {
                    let start = stack.iter().position(|&b| b == next).unwrap_or(0);
                    let mut path: Vec<BranchName> = stack
                        .get(start..)
                        .unwrap_or_default()
                        .iter()
                        .map(|&b| b.clone())
                        .collect();
                    path.push(next.clone());
                    return Err(DagError::CycleDetected { path });
                }
                Some(VisitColor::Visited) => {}
                None => dfs_find_cycle(next, adj, colors, stack)?,
            }
        }
    }

    stack.pop();
    colors.insert(node, VisitColor::Visited);
    Ok(())
}

/// Computes the exact deduplicated reachable subtree size for every node (safe on diamond DAGs).
fn compute_subtree_sizes(
    members: &BTreeSet<BranchName>,
    children: &BTreeMap<BranchName, Vec<BranchName>>,
) -> BTreeMap<BranchName, usize> {
    let mut sizes = BTreeMap::new();
    for root in members {
        sizes.insert(root.clone(), reachable_subtree_size(root, children));
    }
    sizes
}

fn reachable_subtree_size(
    root: &BranchName,
    children: &BTreeMap<BranchName, Vec<BranchName>>,
) -> usize {
    let mut visited: BTreeSet<&BranchName> = BTreeSet::from([root]);
    let mut stack: Vec<&BranchName> = vec![root];
    while let Some(node) = stack.pop() {
        if let Some(kids) = children.get(node) {
            for kid in kids {
                if visited.insert(kid) {
                    stack.push(kid);
                }
            }
        }
    }
    visited.len()
}

fn pop_next_ready(
    ready: &mut BTreeSet<BranchName>,
    sizes: &BTreeMap<BranchName, usize>,
    strategy: TopoStrategy,
) -> Option<BranchName> {
    match strategy {
        TopoStrategy::ForwardMinBranch => ready.pop_first(),
        TopoStrategy::ReverseMaxBranch => ready.pop_last(),
        TopoStrategy::LargestSubtree => {
            let best = ready
                .iter()
                .max_by(|a, b| {
                    let sa = sizes.get(*a).copied().unwrap_or(1);
                    let sb = sizes.get(*b).copied().unwrap_or(1);
                    sa.cmp(&sb).then_with(|| b.cmp(a))
                })?
                .clone();
            ready.remove(&best);
            Some(best)
        }
    }
}

fn format_cycle_path(path: &[BranchName]) -> String {
    path.iter()
        .map(BranchName::as_str)
        .collect::<Vec<_>>()
        .join(" -> ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn br(name: &str) -> Result<BranchName, Box<dyn std::error::Error>> {
        Ok(BranchName::new(name)?)
    }

    #[test]
    fn dual_orders_respect_edges_and_flip_independent_roots()
    -> Result<(), Box<dyn std::error::Error>> {
        let members = vec![br("a")?, br("b")?, br("c")?, br("d")?];
        let edges = vec![StackEdge {
            after: br("a")?,
            member: br("b")?,
        }];
        let (forward, reverse) = dual_orders(&members, &edges)?;
        assert_eq!(forward, vec![br("a")?, br("b")?, br("c")?, br("d")?]);
        assert_eq!(reverse, vec![br("d")?, br("c")?, br("a")?, br("b")?]);
        Ok(())
    }

    #[test]
    fn cycle_detection_reports_exact_cycle_path() -> Result<(), Box<dyn std::error::Error>> {
        let members = vec![br("a")?, br("b")?, br("c")?, br("d")?];
        let edges = vec![
            StackEdge {
                after: br("a")?,
                member: br("b")?,
            },
            StackEdge {
                after: br("b")?,
                member: br("c")?,
            },
            StackEdge {
                after: br("c")?,
                member: br("b")?,
            },
        ];
        let err = topological_order(&members, &edges, TopoStrategy::ForwardMinBranch);
        assert_eq!(
            err,
            Err(DagError::CycleDetected {
                path: vec![br("b")?, br("c")?, br("b")?]
            })
        );
        Ok(())
    }

    #[test]
    fn largest_subtree_deduplicates_diamond_dags() -> Result<(), Box<dyn std::error::Error>> {
        // Diamond A -> {B, C} -> D has 4 unique nodes (not 5 via double-counting D).
        // Linear chain X -> Y -> Z -> W -> V has 5 unique nodes and MUST win over the diamond!
        let members = vec![
            br("a")?,
            br("b")?,
            br("c")?,
            br("d")?,
            br("x")?,
            br("y")?,
            br("z")?,
            br("w")?,
            br("v")?,
        ];
        let edges = vec![
            StackEdge {
                after: br("a")?,
                member: br("b")?,
            },
            StackEdge {
                after: br("a")?,
                member: br("c")?,
            },
            StackEdge {
                after: br("b")?,
                member: br("d")?,
            },
            StackEdge {
                after: br("c")?,
                member: br("d")?,
            },
            StackEdge {
                after: br("x")?,
                member: br("y")?,
            },
            StackEdge {
                after: br("y")?,
                member: br("z")?,
            },
            StackEdge {
                after: br("z")?,
                member: br("w")?,
            },
            StackEdge {
                after: br("w")?,
                member: br("v")?,
            },
        ];
        let order = topological_order(&members, &edges, TopoStrategy::LargestSubtree)?;
        assert_eq!(order.first(), Some(&br("x")?));
        Ok(())
    }
}
