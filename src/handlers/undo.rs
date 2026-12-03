use anyhow::{Context, Result};
use colored::Colorize;

use crate::interactive_conflict;
use crate::sync;
use crate::undo;

fn confirm_undo(question: &str, assume_yes: bool) -> bool {
    let rerun_hint = format!(
        "Re-run with {} to undo, or {} to see the changes again",
        "--yes".bold(),
        "--preview".bold()
    );
    interactive_conflict::ask_confirmation(question, &rerun_hint, assume_yes)
}

pub fn handle_undo_pull(
    preview_only: bool,
    assume_yes: bool,
    verbosity: crate::VerbosityLevel,
) -> Result<()> {
    if verbosity != crate::VerbosityLevel::Quiet {
        println!("{}", "Preparing to undo last pull operation...".cyan());
    }

    let preview = undo::preview_undo_pull(None).context("Failed to preview undo operation")?;
    preview.display(verbosity);

    if preview_only {
        if verbosity != crate::VerbosityLevel::Quiet {
            println!("\n{}", "Preview only - no changes made.".yellow());
        }
        return Ok(());
    }

    let undo_is_confirmed = confirm_undo("Restore files to before the pull?", assume_yes);
    if !undo_is_confirmed {
        println!("  {}", "Nothing was changed.".yellow());
        return Ok(());
    }

    if verbosity != crate::VerbosityLevel::Quiet {
        println!("\n{}", "Undoing last pull operation...".cyan());
    }

    let summary = undo::undo_pull(None, None).context("Failed to undo pull operation")?;

    if verbosity == crate::VerbosityLevel::Quiet {
        println!("Pull undone successfully");
    } else {
        println!("\n{}", "SUCCESS".green().bold());
        println!("{summary}");
    }

    Ok(())
}

pub fn handle_undo_push(
    preview_only: bool,
    assume_yes: bool,
    verbosity: crate::VerbosityLevel,
) -> Result<()> {
    if verbosity != crate::VerbosityLevel::Quiet {
        println!("{}", "Preparing to undo last push operation...".cyan());
    }

    let state = sync::SyncState::load()
        .context("Sync not initialized. Run 'claude-code-sync init' first.")?;

    let preview = undo::preview_undo_push(None).context("Failed to preview undo operation")?;
    preview.display(verbosity);

    if preview_only {
        if verbosity != crate::VerbosityLevel::Quiet {
            println!("\n{}", "Preview only - no changes made.".yellow());
        }
        return Ok(());
    }

    let undo_is_confirmed =
        confirm_undo("Reset the sync repository to before the push?", assume_yes);
    if !undo_is_confirmed {
        println!("  {}", "Nothing was changed.".yellow());
        return Ok(());
    }

    if verbosity != crate::VerbosityLevel::Quiet {
        println!("\n{}", "Undoing last push operation...".cyan());
    }

    let summary =
        undo::undo_push(&state.sync_repo_path, None).context("Failed to undo push operation")?;

    if verbosity == crate::VerbosityLevel::Quiet {
        println!("Push undone successfully");
    } else {
        println!("\n{}", "SUCCESS".green().bold());
        println!("{summary}");
    }

    Ok(())
}
