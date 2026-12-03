use anyhow::{Context, Result};
use colored::Colorize;
use inquire::Confirm;
use std::fs;

use crate::interactive_conflict;
use crate::undo;

pub fn handle_cleanup_snapshots(
    dry_run: bool,
    max_count: usize,
    max_age_days: i64,
    interactive: bool,
    verbosity: crate::VerbosityLevel,
) -> Result<()> {
    if verbosity != crate::VerbosityLevel::Quiet {
        if dry_run {
            println!("{}", "Snapshot cleanup (dry run)".cyan().bold());
        } else {
            println!("{}", "Cleaning up old snapshots...".cyan().bold());
        }
        println!(
            "  Keeping: last {} snapshots OR last {} days",
            max_count, max_age_days
        );
        println!();
    }

    if interactive || verbosity == crate::VerbosityLevel::Verbose {
        show_snapshot_details(max_count, max_age_days, verbosity)?;
    }

    if interactive && !dry_run && interactive_conflict::is_interactive() {
        let confirm = Confirm::new("Delete these snapshots? (permanent)")
            .with_default(false)
            .prompt()
            .context("Failed to get confirmation")?;

        if !confirm {
            println!("\n{}", "Cleanup cancelled.".yellow());
            return Ok(());
        }
        println!();
    }

    let config = undo::SnapshotCleanupConfig {
        max_count,
        max_age_days,
    };

    let deleted_count = undo::cleanup_old_snapshots(Some(config), dry_run)
        .context("Failed to cleanup snapshots")?;

    if verbosity == crate::VerbosityLevel::Quiet {
        if !dry_run && deleted_count > 0 {
            println!("Deleted {} snapshots", deleted_count);
        }
    } else {
        if dry_run {
            if deleted_count > 0 {
                println!(
                    "{} {} snapshots would be deleted",
                    "✓".green(),
                    deleted_count
                );
            } else {
                println!("{}", "No snapshots to delete".dimmed());
            }
        } else {
            if deleted_count > 0 {
                println!("{} Deleted {} old snapshots", "✓".green(), deleted_count);
            } else {
                println!("{}", "No old snapshots to delete".dimmed());
            }
        }
    }

    Ok(())
}

fn show_snapshot_details(
    max_count: usize,
    max_age_days: i64,
    verbosity: crate::VerbosityLevel,
) -> Result<()> {
    let snapshots_dir = undo::Snapshot::snapshots_dir()?;

    if !snapshots_dir.exists() {
        println!("{}", "No snapshots directory found.".yellow());
        return Ok(());
    }

    let mut snapshots: Vec<(std::path::PathBuf, time::OffsetDateTime, u64)> = Vec::new();

    for entry in fs::read_dir(&snapshots_dir)? {
        let entry = entry?;
        let path = entry.path();

        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }

        let metadata = fs::metadata(&path)?;
        let file_size = metadata.len();

        if let Ok(content) = fs::read_to_string(&path) {
            if let Ok(snapshot) = serde_json::from_str::<undo::Snapshot>(&content) {
                snapshots.push((path, snapshot.timestamp, file_size));
            }
        }
    }

    snapshots.sort_by_key(|s| std::cmp::Reverse(s.1));

    let now = time::OffsetDateTime::now_utc();
    let age_threshold = now - time::Duration::days(max_age_days);

    println!("{}", "Current Snapshot Inventory:".bold().cyan());
    println!("{}", "=".repeat(80).cyan());

    println!(
        "\n{} ({} total)",
        "Snapshots:".bold().green(),
        snapshots.len()
    );
    let mut keep_count = 0;
    let mut delete_count = 0;
    let mut total_size = 0u64;

    for (idx, (path, timestamp, size)) in snapshots.iter().enumerate() {
        total_size += size;
        let within_count_limit = idx < max_count;
        let within_age_limit = *timestamp >= age_threshold;
        let will_keep = within_count_limit || within_age_limit;

        if will_keep {
            keep_count += 1;
        } else {
            delete_count += 1;
        }

        if verbosity == crate::VerbosityLevel::Verbose {
            let status = if will_keep {
                "KEEP".green()
            } else {
                "DELETE".red()
            };

            let age = now - *timestamp;
            let days = age.whole_days();

            println!(
                "  [{}] {} - {} days old - {:.1} KB",
                status,
                path.file_name().unwrap().to_string_lossy().dimmed(),
                days,
                *size as f64 / 1024.0
            );
        }
    }

    if verbosity != crate::VerbosityLevel::Verbose {
        println!(
            "  {} to keep, {} to delete ({:.1} KB total)",
            keep_count.to_string().green(),
            delete_count.to_string().red(),
            total_size as f64 / 1024.0
        );
    }

    println!("\n{}", "Summary:".bold());
    println!("  {} Total snapshots: {}", "•".cyan(), snapshots.len());
    println!("  {} Will keep: {}", "•".green(), keep_count);
    println!("  {} Will delete: {}", "•".red(), delete_count);
    println!(
        "  {} Total disk space: {:.2} MB",
        "•".cyan(),
        total_size as f64 / (1024.0 * 1024.0)
    );

    if delete_count > 0 {
        let freed_space = (delete_count as u64 * (total_size / snapshots.len().max(1) as u64))
            as f64
            / (1024.0 * 1024.0);
        println!(
            "  {} Space to be freed: ~{:.2} MB",
            "•".yellow(),
            freed_space
        );
    }

    println!();

    Ok(())
}
