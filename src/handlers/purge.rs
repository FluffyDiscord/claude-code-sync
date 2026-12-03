use anyhow::{bail, Result};
use colored::Colorize;
use std::path::Path;

use crate::filter::FilterConfig;
use crate::purge::{self, PurgePlan, PurgeReport};
use crate::sync::{discovery::claude_projects_dir, SyncState};

pub fn handle_purge(older_than_days: Option<u32>, dry_run: bool, assume_yes: bool) -> Result<()> {
    let state = SyncState::load()?;
    let filter = FilterConfig::load()?;
    let repo = purge::open_sync_repo(&state.sync_repo_path)?;
    crate::sync::limit_checkout(&repo, &filter)?;
    let claude_dir = crate::sync::discovery::claude_home_dir()?;
    let configured = older_than_days.or(filter.purge_older_than_days);
    let days = purge::retention_days(&claude_dir, configured);

    let plan = purge::plan(
        &claude_projects_dir()?,
        &state.sync_repo_path.join(&filter.sync_subdirectory),
        days,
    )?;

    describe(&plan);
    if plan.is_empty() || dry_run {
        return Ok(());
    }

    let purge_is_confirmed = confirm_purge(&plan, assume_yes);
    if !purge_is_confirmed {
        println!("  {}", "Nothing was deleted.".yellow());
        return Ok(());
    }

    purge::ensure_nothing_uncommitted(&repo)?;

    let report = purge::apply(&plan)?;
    let committed = purge::commit_removals(&repo, &plan, &report);
    report_outcome(&report, matches!(committed, Ok(true)));
    committed?;
    Ok(())
}

pub fn purge_after_sync(filter: &FilterConfig, repo_root: &Path) -> Result<()> {
    if !filter.purge_after_sync {
        return Ok(());
    }
    let repo = purge::open_sync_repo(repo_root)?;
    let has_uncommitted_changes = repo.has_changes()?;
    if has_uncommitted_changes {
        println!(
            "  {} the purge: the sync repository has uncommitted changes. \
             The next sync purges once this push commits them.",
            "Skipped".yellow()
        );
        return Ok(());
    }

    let claude_dir = crate::sync::discovery::claude_home_dir()?;
    let days = purge::retention_days(&claude_dir, filter.purge_older_than_days);
    let plan = purge::plan(
        &claude_projects_dir()?,
        &repo_root.join(&filter.sync_subdirectory),
        days,
    )?;
    if plan.is_empty() {
        return Ok(());
    }

    println!(
        "  {} {} transcripts older than {} days...",
        "Purging".cyan(),
        plan.targets.len(),
        plan.retention_days
    );
    let report = purge::apply(&plan)?;
    report_outcome(&report, false);
    Ok(())
}

fn describe(plan: &PurgePlan) {
    println!(
        "{}",
        format!(
            "=== Purge: transcripts older than {} days ===",
            plan.retention_days
        )
        .bold()
        .cyan()
    );
    if let Some(cutoff) = plan.cutoff {
        println!(
            "  {} {}",
            "Cutoff:".bold(),
            crate::datetime::format_utc(cutoff, crate::datetime::DATE)
        );
    }
    if plan.undated > 0 {
        println!(
            "  {} {} sessions have no readable date and are never purged",
            "•".dimmed(),
            plan.undated
        );
    }
    if plan.unreadable > 0 {
        println!(
            "  {} {} transcripts could not be read and were left alone",
            "•".dimmed(),
            plan.unreadable
        );
    }
    if plan.unsynced > 0 {
        println!(
            "  {} {} old sessions stay: the sync repository's last commit lacks some of their entries or files",
            "•".dimmed(),
            plan.unsynced
        );
    }
    if plan.is_empty() {
        println!("  {} Nothing has aged out", "✓".green());
        return;
    }

    println!(
        "  {} {} sessions, {:.1} MB, oldest {} days",
        "•".cyan(),
        plan.targets.len(),
        plan.total_bytes() as f64 / (1024.0 * 1024.0),
        plan.oldest_age_days()
    );
    for target in plan.targets.iter().take(10) {
        println!(
            "    {} {} — last active {} ({} days)",
            "-".dimmed(),
            target.session_id,
            crate::datetime::format_utc(target.last_activity, crate::datetime::DATE),
            target.age_days
        );
    }
    if plan.targets.len() > 10 {
        println!("    {} and {} more", "-".dimmed(), plan.targets.len() - 10);
    }
    println!(
        "  {}",
        "Deleted from this machine AND from the sync repository; its git history keeps every transcript"
            .dimmed()
    );
}

fn confirm_purge(plan: &PurgePlan, assume_yes: bool) -> bool {
    let question = format!(
        "Delete {} sessions here and in the sync repo?",
        plan.targets.len()
    );
    let rerun_hint = format!(
        "Re-run with {} to delete, or {} to see the list again",
        "--yes".bold(),
        "--dry-run".bold()
    );
    crate::interactive_conflict::ask_confirmation(&question, &rerun_hint, assume_yes)
}

fn report_outcome(report: &PurgeReport, committed: bool) {
    println!(
        "  {} Purged {} sessions ({} files, {:.1} MB)",
        "✓".green(),
        report.sessions,
        report.files,
        report.bytes as f64 / (1024.0 * 1024.0)
    );
    if committed {
        println!(
            "    {}",
            "Committed in the sync repository; push to share the removal".dimmed()
        );
    }
    if !report.changed.is_empty() {
        println!(
            "  {} Kept {} sessions that changed after the check; the next purge checks them again: {}",
            "!".yellow(),
            report.changed.len(),
            report.changed.join(", ")
        );
    }
    for failure in &report.failures {
        println!("  {} {}", "!".yellow(), failure);
    }
}

pub fn validate_older_than(days: Option<u32>) -> Result<()> {
    if let Some(days) = days {
        if days < purge::MINIMUM_RETENTION_DAYS {
            bail!(
                "--older-than must be at least {} days",
                purge::MINIMUM_RETENTION_DAYS
            );
        }
    }
    Ok(())
}
