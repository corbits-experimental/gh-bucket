//! Terminal formatting helpers and human-readable views built on `squelch::style`.

use bucket_core::fold::{BisectVerdict, ProbeOutcome};
use bucket_core::types::{
    BranchName, ConflictPartner, ConflictReport, GitOid, PinsFile, RepoId, SkippedDependent,
};
use squelch::style::{Align, Badge, Card, Color, Palette, Style, Table};

use crate::commands::{
    CheckOutput, CheckoutOutput, CreateOutput, InspectOutput, MutationOutput, PinOutput,
    PinsDiffOutput, StackSuggestion,
};
use crate::push::PushPlan;

/// Renders text in muted terminal style.
#[must_use]
pub fn styled_muted(text: &str) -> String {
    Style::new().fg(Palette::MUTED).render(text)
}

/// Renders text in bold terminal style.
#[must_use]
pub fn styled_bold(text: &str) -> String {
    Style::new().bold().render(text)
}

/// Renders text in bold accent terminal style.
#[must_use]
pub fn styled_accent(text: &str) -> String {
    Style::new().fg(Palette::ACCENT).bold().render(text)
}

/// Formats a fixed-width muted key alongside a value for summary cards.
#[must_use]
pub fn styled_kv(label: &str, value: &str) -> String {
    format!("{}  {value}", styled_muted(&format!("{label:<18}")))
}

/// Formats a section heading with an accent title and muted item count.
#[must_use]
pub fn section_heading(title: &str, count: usize) -> String {
    format!(
        "{} {}",
        styled_accent(title),
        styled_muted(&format!("({count})"))
    )
}

/// Renders a colored status badge.
#[must_use]
pub fn status_badge(label: &str, color: Color) -> String {
    Badge::new(label).fg(color).render()
}

/// Formats a comma-separated list of branch names.
#[must_use]
pub fn format_branch_list(branches: &[BranchName]) -> String {
    branches
        .iter()
        .map(BranchName::as_str)
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn format_inspect_human(out: &InspectOutput) -> String {
    let manifest = &out.manifest;
    let repo_label = manifest.repo().map_or("(offline/local)", RepoId::as_str);
    let card = Card::new("bucket inspect")
        .line(styled_kv("repo", &styled_bold(repo_label)))
        .line(styled_kv("base_sha", manifest.base_sha().as_str()))
        .line(styled_kv("tree_sha", manifest.tree_sha().as_str()))
        .line(styled_kv(
            "members",
            &styled_bold(&manifest.members().len().to_string()),
        ))
        .line(styled_kv("edges", &manifest.edges().len().to_string()))
        .line(styled_kv("token_len", &format!("{} chars", out.token_len)))
        .render();

    let mut sections = vec![card];
    if !manifest.members().is_empty() {
        let mut table = Table::new(["PR", "HEAD", "Branch"]).align_col(0, Align::Right);
        for member in manifest.members() {
            let pr_label = member
                .pr
                .map_or_else(|| styled_muted("-"), |pr| styled_accent(&format!("#{pr}")));
            table = table.row([
                pr_label,
                styled_muted(member.head_sha.short()),
                styled_bold(member.branch.as_str()),
            ]);
        }
        sections.push(format!(
            "{}\n{}",
            section_heading("Members", manifest.members().len()),
            table.render()
        ));
    }

    if !manifest.edges().is_empty() {
        let mut edges_table = Table::new(["After", "Member"]);
        for edge in manifest.edges() {
            edges_table = edges_table.row([edge.after.as_str(), edge.member.as_str()]);
        }
        sections.push(format!(
            "{}\n{}",
            section_heading("Mini-stack Edges", manifest.edges().len()),
            edges_table.render()
        ));
    }

    sections.join("\n\n")
}

pub(crate) fn format_mutation_human(out: &MutationOutput) -> String {
    let pr_suffix = out.pr.map_or(String::new(), |pr| format!(" (PR #{pr})"));
    let action_badge = if out.action == "add" {
        status_badge("ADD", Palette::SUCCESS)
    } else {
        status_badge("DROP", Palette::WARN)
    };
    let mut card = Card::new(format!("bucket {}", out.action)).line(styled_kv(
        "action",
        &format!(
            "{action_badge} {}{pr_suffix}",
            styled_bold(out.branch.as_str())
        ),
    ));
    if !out.cascade_dropped.is_empty() {
        card = card.line(styled_kv(
            "cascaded",
            &format_branch_list(&out.cascade_dropped),
        ));
    }
    let summary = card
        .line(styled_kv(
            "members",
            &styled_bold(&out.member_count.to_string()),
        ))
        .line(styled_kv("tree_sha", out.tree_sha.as_str()))
        .line(styled_kv("commit_sha", out.commit_sha.as_str()))
        .line(styled_kv("elapsed_ms", &format!("{:.2}", out.elapsed_ms)))
        .line(styled_kv("token_len", &format!("{} chars", out.token_len)))
        .render();

    format!("{summary}\n\n{} {}", styled_muted("token:"), out.token)
}

pub(crate) fn format_checkout_human(out: &CheckoutOutput) -> String {
    let badge = if out.verified {
        format!(
            "{} {}",
            status_badge("PASS", Palette::SUCCESS),
            styled_muted("(BYTE-IDENTICAL)")
        )
    } else {
        status_badge("FAIL", Palette::ERROR)
    };
    Card::new("bucket checkout")
        .line(styled_kv("verified", &badge))
        .line(styled_kv("out_dir", &out.out_dir.display().to_string()))
        .line(styled_kv(
            "expected_tree_sha",
            out.expected_tree_sha.as_str(),
        ))
        .line(styled_kv("disk_tree_sha", out.disk_tree_sha.as_str()))
        .line(styled_kv("elapsed_ms", &format!("{:.2}", out.elapsed_ms)))
        .render()
}

pub(crate) fn format_pin_human(out: &PinOutput) -> String {
    let repo_label = out.repo.as_ref().map_or("(local)", RepoId::as_str);
    Card::new("bucket pin")
        .line(styled_kv(
            "pin",
            &format!(
                "{} {}",
                status_badge("PINNED", Palette::SUCCESS),
                styled_bold(out.name.as_str())
            ),
        ))
        .line(styled_kv("repo", repo_label))
        .line(styled_kv(
            "members",
            &styled_bold(&out.member_count.to_string()),
        ))
        .line(styled_kv("tree_sha", out.tree_sha.short()))
        .line(styled_kv("file", &out.file.display().to_string()))
        .render()
}

pub(crate) fn format_pins_list_human(pf: &PinsFile, file_display: &str) -> String {
    if pf.pins.is_empty() {
        return styled_muted(&format!("no pins recorded in {file_display}"));
    }
    let mut table = Table::new(["Pin", "Members", "Tree", "Repo"]).align_col(1, Align::Right);
    for (name, entry) in &pf.pins {
        let repo_label = entry.repo.as_ref().map_or("(local)", RepoId::as_str);
        table = table.row([
            styled_bold(name.as_str()),
            entry.member_count.to_string(),
            styled_muted(entry.tree_sha.short()),
            repo_label.to_owned(),
        ]);
    }
    format!(
        "{}\n{}",
        section_heading("Pins", pf.pins.len()),
        table.render()
    )
}

pub(crate) fn format_create_human(report: &CreateOutput) -> String {
    let repo_label = report
        .repo
        .as_ref()
        .map_or("(offline/local)", RepoId::as_str);
    let composable_badge = if report.composable {
        status_badge("COMPOSABLE", Palette::SUCCESS)
    } else if report.forced {
        status_badge("PARTIAL (FORCED)", Palette::WARN)
    } else {
        status_badge("CONFLICTS", Palette::ERROR)
    };
    let oi_badge = if report.order_proof.identical {
        format!(
            "{} {}",
            status_badge("PASS", Palette::SUCCESS),
            styled_muted("(BYTE-IDENTICAL)")
        )
    } else {
        format!(
            "{} {}",
            status_badge("FAIL", Palette::ERROR),
            styled_muted("(ORDER-DEPENDENT)")
        )
    };
    let rev_label = report
        .order_proof
        .reverse_tree_sha
        .as_ref()
        .map_or("(conflict)", GitOid::as_str);

    let mut card = Card::new("bucket create")
        .line(styled_kv("status", &composable_badge))
        .line(styled_kv("repo", &styled_bold(repo_label)))
        .line(styled_kv(
            "base",
            &format!(
                "{} {}",
                styled_bold(report.base_branch.as_str()),
                styled_muted(report.base_sha.short())
            ),
        ))
        .line(styled_kv(
            "members",
            &format!(
                "{} clean / {} candidate ({} conflicts, {} skipped)",
                styled_bold(&report.clean_members.to_string()),
                report.candidate_members,
                report.conflict_count,
                report.skipped_dependents_count
            ),
        ))
        .line(styled_kv("tree_sha", report.tree_sha.as_str()))
        .line(styled_kv("commit_sha", report.commit_sha.as_str()))
        .line(styled_kv("order_proof", &oi_badge))
        .line(styled_kv(
            "forward_tree",
            report.order_proof.forward_tree_sha.short(),
        ))
        .line(styled_kv("reverse_tree", rev_label));
    if let Some(ref reason) = report.order_proof.reason {
        card = card.line(styled_kv("reason", reason));
    }
    let summary = card
        .line(styled_kv(
            "elapsed_ms",
            &format!("{:.2}", report.elapsed_ms),
        ))
        .line(styled_kv(
            "token_len",
            &format!("{} chars", report.token_len),
        ))
        .render();

    let mut sections = vec![summary];

    if !report.conflicts.is_empty() {
        sections.push(format_conflicts_section(&report.conflicts));
    }

    if !report.stack_suggestions.is_empty() {
        sections.push(format_stack_suggestions_section(&report.stack_suggestions));
    }

    if !report.skipped_dependents.is_empty() {
        sections.push(format_skipped_dependents_section(
            &report.skipped_dependents,
        ));
    }

    sections.push(format!("{} {}", styled_muted("token:"), report.token));
    sections.join("\n\n")
}

fn format_conflicts_section(conflicts: &[ConflictReport]) -> String {
    let mut table =
        Table::new(["PR", "Branch", "Root Partner", "Files"]).align_col(0, Align::Right);
    for conflict in conflicts {
        let pr_label = conflict
            .pr
            .map_or_else(|| styled_muted("-"), |pr| styled_accent(&format!("#{pr}")));
        if conflict.attributions.is_empty() {
            table = table.row([
                pr_label,
                styled_bold(conflict.branch.as_str()),
                styled_muted("-"),
                conflict.files.join(", "),
            ]);
        } else {
            for (idx, attr) in conflict.attributions.iter().enumerate() {
                let row_pr = if idx == 0 {
                    pr_label.clone()
                } else {
                    String::new()
                };
                let row_branch = if idx == 0 {
                    styled_bold(conflict.branch.as_str())
                } else {
                    String::new()
                };
                table = table.row([
                    row_pr,
                    row_branch,
                    format_partner(&attr.partner),
                    attr.files.join(", "),
                ]);
            }
        }
    }
    format!(
        "{}\n{}",
        section_heading("Conflicts", conflicts.len()),
        table.render()
    )
}

fn format_stack_suggestions_section(suggestions: &[StackSuggestion]) -> String {
    let mut table = Table::new(["Branch", "Partner", "Files", "Suggested Command"]);
    for sug in suggestions {
        table = table.row([
            styled_bold(sug.member.as_str()),
            format_partner(&sug.partner),
            sug.files.join(", "),
            sug.suggested_command.clone(),
        ]);
    }
    format!(
        "{}\n{}",
        section_heading("Stack Suggestions", suggestions.len()),
        table.render()
    )
}

fn format_skipped_dependents_section(skipped_dependents: &[SkippedDependent]) -> String {
    let mut table = Table::new(["PR", "Branch", "Blocked By"]).align_col(0, Align::Right);
    for skipped in skipped_dependents {
        let pr_label = skipped
            .pr
            .map_or_else(|| styled_muted("-"), |pr| styled_accent(&format!("#{pr}")));
        table = table.row([
            pr_label,
            styled_bold(skipped.branch.as_str()),
            skipped.blocked_by.as_str().to_owned(),
        ]);
    }
    format!(
        "{}\n{}",
        section_heading("Skipped Dependents", skipped_dependents.len()),
        table.render()
    )
}

pub(crate) fn format_check_human(out: &CheckOutput) -> String {
    let oi_badge = if out.tree_matches_token {
        format!(
            "{} {}",
            status_badge("PASS", Palette::SUCCESS),
            styled_muted("(BYTE-IDENTICAL)")
        )
    } else {
        status_badge("FAIL", Palette::ERROR)
    };
    let rev_label = out
        .order_proof
        .reverse_tree_sha
        .as_ref()
        .map_or("(conflict)", GitOid::as_str);

    let mut card = Card::new("bucket check")
        .line(styled_kv("order_proof", &oi_badge))
        .line(styled_kv("token_tree_sha", out.token_tree_sha.as_str()))
        .line(styled_kv(
            "forward_tree_sha",
            out.order_proof.forward_tree_sha.as_str(),
        ))
        .line(styled_kv("reverse_tree_sha", rev_label));
    if let Some(ref reason) = out.order_proof.reason {
        card = card.line(styled_kv("order_reason", reason));
    }
    if let Some(ref run) = out.command_run {
        let cmd_badge = if run.passed {
            status_badge("PASS", Palette::SUCCESS)
        } else {
            status_badge("FAIL", Palette::ERROR)
        };
        card = card.line(styled_kv(
            "command",
            &format!(
                "{cmd_badge} {} {}",
                styled_muted(&format!(
                    "(exit {}, {:.2}ms)",
                    run.exit_code, run.elapsed_ms
                )),
                run.command
            ),
        ));
    }

    let mut sections = vec![card.render()];

    if !out.bisect_steps.is_empty() {
        let mut table = Table::new(["Step", "Outcome", "Prefix", "Reason", "Time"])
            .align_col(0, Align::Right)
            .align_col(4, Align::Right);
        for step in &out.bisect_steps {
            let outcome_badge = match step.outcome {
                ProbeOutcome::Pass => status_badge("PASS", Palette::SUCCESS),
                ProbeOutcome::Fail => status_badge("FAIL", Palette::ERROR),
            };
            table = table.row([
                step.step.to_string(),
                outcome_badge,
                format!("[{}]", format_branch_list(&step.prefix)),
                step.reason.to_owned(),
                styled_muted(&format!("{:.2}ms", step.elapsed_ms)),
            ]);
        }
        sections.push(format!(
            "{}\n{}",
            section_heading("Bisection Trace", out.bisect_steps.len()),
            table.render()
        ));
    }

    if let Some(ref verdict) = out.bisect_verdict {
        sections.push(format_bisect_verdict_card(verdict));
    }

    sections.join("\n\n")
}

fn format_bisect_verdict_card(verdict: &BisectVerdict) -> String {
    let (badge, detail) = match verdict {
        BisectVerdict::Culprit {
            member,
            index,
            runs,
        } => (
            status_badge("CULPRIT", Palette::ERROR),
            format!(
                "{} (order position {}, confirmed in {runs} runs)",
                styled_bold(member.as_str()),
                index + 1
            ),
        ),
        BisectVerdict::InteractingPair {
            member_a,
            member_b,
            runs,
        } => (
            status_badge("INTERACTING PAIR", Palette::ERROR),
            format!(
                "{} + {} (confirmed in {runs} runs)",
                styled_bold(member_a.as_str()),
                styled_bold(member_b.as_str())
            ),
        ),
        BisectVerdict::BaseAlreadyFails { runs } => (
            status_badge("BASE FAILS", Palette::WARN),
            format!("base already fails (confirmed in {runs} runs)"),
        ),
        BisectVerdict::Flaky { detail, runs } => (
            status_badge("FLAKY", Palette::WARN),
            format!("{detail} ({runs} runs)"),
        ),
        BisectVerdict::Empty => (
            status_badge("EMPTY", Palette::MUTED),
            "empty bucket".to_owned(),
        ),
    };
    Card::new("bisect verdict")
        .line(format!("{badge}  {detail}"))
        .render()
}

pub(crate) fn format_pins_diff_human(out: &PinsDiffOutput) -> String {
    let summary = Card::new(format!("pins diff {} -> {}", out.from, out.to))
        .line(styled_kv(
            "base_changed",
            &out.diff.base_changed.to_string(),
        ))
        .line(styled_kv(
            "tree_changed",
            &out.diff.tree_changed.to_string(),
        ))
        .line(styled_kv(
            "changes",
            &format!(
                "+{} added, -{} removed, ~{} updated",
                out.diff.added.len(),
                out.diff.removed.len(),
                out.diff.updated.len()
            ),
        ))
        .render();

    let total = out.diff.added.len() + out.diff.removed.len() + out.diff.updated.len();
    if total == 0 {
        return summary;
    }

    let mut table = Table::new(["Change", "PR", "Branch", "Head"]).align_col(1, Align::Right);
    for m in &out.diff.added {
        let pr_label =
            m.pr.map_or_else(|| styled_muted("-"), |pr| styled_accent(&format!("#{pr}")));
        table = table.row([
            status_badge("ADD", Palette::SUCCESS),
            pr_label,
            styled_bold(m.branch.as_str()),
            styled_muted(m.head_sha.short()),
        ]);
    }
    for m in &out.diff.removed {
        let pr_label =
            m.pr.map_or_else(|| styled_muted("-"), |pr| styled_accent(&format!("#{pr}")));
        table = table.row([
            status_badge("DEL", Palette::ERROR),
            pr_label,
            styled_bold(m.branch.as_str()),
            styled_muted(m.head_sha.short()),
        ]);
    }
    for u in &out.diff.updated {
        let pr_label =
            u.pr.map_or_else(|| styled_muted("-"), |pr| styled_accent(&format!("#{pr}")));
        table = table.row([
            status_badge("UPD", Palette::WARN),
            pr_label,
            styled_bold(u.branch.as_str()),
            styled_muted(&format!("{} -> {}", u.old_sha.short(), u.new_sha.short())),
        ]);
    }

    format!("{summary}\n\n{}", table.render())
}

pub(crate) fn format_push_human(plan: &PushPlan) -> String {
    let mode_badge = if plan.dry_run {
        format!(
            "{} {}",
            status_badge("DRY-RUN", Palette::WARN),
            styled_muted("(pass --apply to push)")
        )
    } else {
        status_badge("APPLIED", Palette::SUCCESS)
    };
    let repo_label = plan.repo.as_ref().map_or("(offline/local)", RepoId::as_str);
    let summary = Card::new("bucket push")
        .line(styled_kv("mode", &mode_badge))
        .line(styled_kv("repo", &styled_bold(repo_label)))
        .line(styled_kv("remote", plan.remote.as_str()))
        .line(styled_kv(
            "batches",
            &format!(
                "{} ({} branches, max {} per push)",
                plan.batches.len(),
                plan.total_branches,
                plan.max_branches_per_push
            ),
        ))
        .render();

    if plan.batches.is_empty() {
        return summary;
    }

    let mut table = Table::new(["Batch", "Branches", "Command"]).align_col(0, Align::Right);
    for batch in &plan.batches {
        let branches: Vec<BranchName> = batch.branches.iter().map(|b| b.branch.clone()).collect();
        table = table.row([
            batch.batch.to_string(),
            format_branch_list(&branches),
            batch.command.clone(),
        ]);
    }

    format!(
        "{summary}\n\n{}\n{}",
        section_heading("Push Batches", plan.batches.len()),
        table.render()
    )
}

fn format_partner(partner: &ConflictPartner) -> String {
    match partner {
        ConflictPartner::Base(branch) => format!("base '{branch}'"),
        ConflictPartner::Member(branch) => format!("branch '{branch}'"),
        ConflictPartner::MultiWay(branches) => {
            format!("multi-way [{}]", format_branch_list(branches))
        }
    }
}
