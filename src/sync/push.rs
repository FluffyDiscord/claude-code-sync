use anyhow::{Context, Result};
use colored::Colorize;
use indicatif::ProgressIterator;
use inquire::Confirm;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use crate::filter::FilterConfig;
use crate::git::{self, GitRepo};
use crate::history::{
    ConversationSummary, OperationHistory, OperationRecord, OperationType, SyncOperation,
};
use crate::interactive_conflict;

use super::discovery::{
    claude_home_dir, claude_projects_dir, discover_sessions, find_colliding_projects,
    find_transcripts, summarize_transcripts,
};
use super::state::SyncState;
use super::MAX_CONVERSATIONS_TO_DISPLAY;

#[derive(Debug, Clone)]
pub struct PlannedSessionPush {
    pub session_index: usize,
    pub relative_path: PathBuf,
    pub operation: SyncOperation,
}

#[derive(Debug, Default)]
pub struct PushPlan {
    pub entries: Vec<PlannedSessionPush>,
    pub added: usize,
    pub modified: usize,
    pub unchanged: usize,
    pub skipped_no_cwd: usize,
}

impl PushPlan {
    fn record(&mut self, entry: PlannedSessionPush) {
        match entry.operation {
            SyncOperation::Added => self.added += 1,
            SyncOperation::Modified => self.modified += 1,
            _ => self.unchanged += 1,
        }
        self.entries.push(entry);
    }
}

#[derive(Debug, Default)]
pub struct PushReport {
    pub added: usize,
    pub modified: usize,
    pub unchanged: usize,
    pub skipped_no_cwd: usize,
    pub artifacts: crate::artifacts::engine::ArtifactReport,
}

fn compute_relative_path(
    session: &crate::parser::ConversationSession,
    claude_dir: &Path,
    filter: &FilterConfig,
) -> Option<PathBuf> {
    let full_relative = session
        .file_path
        .strip_prefix(claude_dir)
        .unwrap_or(&session.file_path);

    let mut parts = full_relative.components();
    let encoded_dir = parts.next()?.as_os_str().to_str()?;
    if let Some(id) = crate::project_map::canonical_id(&filter.project_map, encoded_dir) {
        return Some(Path::new(&id).join(parts.as_path()));
    }

    if filter.use_project_name_only {
        let project_name = session.project_name()?;
        return Some(PathBuf::from(project_name).join(parts.as_path()));
    }

    Some(full_relative.to_path_buf())
}

fn has_lines_the_repo_copy_lacks(
    session: &crate::parser::ConversationSession,
    repo_copy: &crate::parser::ConversationSession,
) -> Result<bool> {
    let is_identical = repo_copy.content_hash() == session.content_hash();
    if is_identical {
        return Ok(false);
    }
    let local_lines = session.load_entries()?;
    let repo_lines = repo_copy.load_entries()?;
    let local_only = crate::merge::lines_to_append(&repo_lines, &local_lines)?;
    Ok(!local_only.is_empty())
}

fn load_repo_copy(dest_path: &Path) -> Result<Vec<crate::parser::TranscriptLine>> {
    crate::parser::ConversationSession::from_file(dest_path)?.load_entries()
}

fn describe_change(changes_repo_copy: bool) -> SyncOperation {
    if changes_repo_copy {
        SyncOperation::Modified
    } else {
        SyncOperation::Unchanged
    }
}

pub fn push_session(
    session: &crate::parser::ConversationSession,
    dest_path: &Path,
) -> Result<SyncOperation> {
    let pushed = write_into_repo_copy(session, dest_path);
    match pushed {
        Err(error) if error.is::<crate::parser::TranscriptBusy>() => Ok(SyncOperation::Unchanged),
        other => other,
    }
}

fn skips_git_lfs_pointer(dest_path: &Path) -> Result<bool> {
    let is_lfs_pointer = crate::parser::is_git_lfs_pointer(dest_path)?;
    if is_lfs_pointer {
        log::warn!(
            "Skipped {}: the sync repository holds a Git LFS pointer for it; run `git lfs pull` there",
            dest_path.display()
        );
    }
    Ok(is_lfs_pointer)
}

fn merge_into_unreadable_repo_copy(
    session: &crate::parser::ConversationSession,
    dest_path: &Path,
    error: &anyhow::Error,
) -> Result<SyncOperation> {
    let is_skipped = skips_git_lfs_pointer(dest_path)?;
    if is_skipped {
        return Ok(SyncOperation::Unchanged);
    }
    let local_lines = session.load_entries()?;
    let wrote = crate::parser::append_missing_lines_keeping_every_line(dest_path, &local_lines)?;
    if wrote {
        log::warn!(
            "Kept every line of {} and added the local lines it lacks; some of its lines failed to parse: {error:#}",
            dest_path.display()
        );
    }
    Ok(describe_change(wrote))
}

fn write_into_repo_copy(
    session: &crate::parser::ConversationSession,
    dest_path: &Path,
) -> Result<SyncOperation> {
    if !dest_path.exists() {
        session.copy_to(dest_path)?;
        return Ok(SyncOperation::Added);
    }
    let repo_lines = match load_repo_copy(dest_path) {
        Ok(lines) => lines,
        Err(error) => return merge_into_unreadable_repo_copy(session, dest_path, &error),
    };
    let local_lines = session.load_entries()?;
    let repo_only = crate::merge::lines_to_append(&local_lines, &repo_lines)?;
    if repo_only.is_empty() {
        session.copy_to(dest_path)?;
        return Ok(SyncOperation::Modified);
    }
    let wrote = crate::parser::write_entries_dropping_half_written_line(dest_path, &local_lines)?;
    Ok(describe_change(wrote))
}

fn has_lines_the_undiscovered_repo_copy_lacks(
    session: &crate::parser::ConversationSession,
    dest_path: &Path,
) -> Result<bool> {
    let parsed = crate::parser::ConversationSession::from_file(dest_path);
    if let Ok(repo_copy) = parsed {
        return has_lines_the_repo_copy_lacks(session, &repo_copy);
    }
    let is_skipped = skips_git_lfs_pointer(dest_path)?;
    if is_skipped {
        return Ok(false);
    }
    let local_lines = session.load_entries()?;
    let holds_every_line = crate::parser::holds_every_line(dest_path, &local_lines)?;
    Ok(!holds_every_line)
}

fn plan_repo_copy(
    session: &crate::parser::ConversationSession,
    dest_path: &Path,
    discovered_repo_copy: Option<&crate::parser::ConversationSession>,
) -> Result<SyncOperation> {
    if let Some(repo_copy) = discovered_repo_copy {
        let lacks_local_lines = has_lines_the_repo_copy_lacks(session, repo_copy)?;
        return Ok(describe_change(lacks_local_lines));
    }
    let is_in_repo = dest_path.exists();
    if !is_in_repo {
        return Ok(SyncOperation::Added);
    }
    let lacks_local_lines = has_lines_the_undiscovered_repo_copy_lacks(session, dest_path)?;
    Ok(describe_change(lacks_local_lines))
}

pub fn needs_copy(entry: &PlannedSessionPush, dest_path: &Path) -> bool {
    if entry.operation != SyncOperation::Unchanged {
        return true;
    }
    !dest_path.exists()
}

pub fn plan_push(
    sessions: &[crate::parser::ConversationSession],
    claude_dir: &Path,
    projects_dir: &Path,
    filter: &FilterConfig,
) -> Result<PushPlan> {
    let existing_sessions = if projects_dir.exists() {
        discover_sessions(projects_dir, filter)?
    } else {
        Vec::new()
    };
    let pending_moves = crate::project_map::pending_mapped_moves(filter, projects_dir);
    let path_after_moves = |path: &Path| {
        pending_moves.iter().find_map(|(encoded, id)| {
            let rest = path.strip_prefix(projects_dir.join(encoded)).ok()?;
            Some(projects_dir.join(id).join(rest))
        })
    };
    let mut existing_map = HashMap::new();
    for existing in &existing_sessions {
        match path_after_moves(&existing.file_path) {
            Some(moved) => {
                existing_map.entry(moved).or_insert(existing);
            }
            None => {
                existing_map.insert(existing.file_path.clone(), existing);
            }
        }
    }

    let mut plan = PushPlan::default();

    for (session_index, session) in sessions.iter().enumerate() {
        let relative_path = match compute_relative_path(session, claude_dir, filter) {
            Some(path) => path,
            None => {
                plan.skipped_no_cwd += 1;
                log::debug!("Skipping session {} (no cwd)", session.session_id);
                continue;
            }
        };

        let dest_path = projects_dir.join(&relative_path);
        let discovered_repo_copy = existing_map.get(&dest_path).copied();
        let operation = plan_repo_copy(session, &dest_path, discovered_repo_copy)?;

        plan.record(PlannedSessionPush {
            session_index,
            relative_path,
            operation,
        });
    }

    Ok(plan)
}

fn print_push_plan(
    plan: &PushPlan,
    session_count: usize,
    artifact_report: &crate::artifacts::engine::ArtifactReport,
    verbosity: crate::VerbosityLevel,
) {
    use crate::VerbosityLevel;

    if verbosity != VerbosityLevel::Quiet {
        println!();
        println!("{}", "Push Summary:".bold().cyan());
        println!("  {} Added: {}", "•".green(), plan.added);
        println!("  {} Modified: {}", "•".yellow(), plan.modified);
        println!("  {} Unchanged: {}", "•".dimmed(), plan.unchanged);
        let total_with_cwd = session_count.saturating_sub(plan.skipped_no_cwd);
        println!(
            "  {} Skipped (no cwd): {}",
            "•".dimmed(),
            plan.skipped_no_cwd
        );
        println!(
            "  {} Sessions (with project context): {}",
            "•".cyan(),
            total_with_cwd
        );
        if !artifact_report.counts.is_empty() {
            println!(
                "  {} Artifacts: {} added, {} modified, {} deleted, {} unchanged",
                "•".cyan(),
                artifact_report.total_added(),
                artifact_report.total_modified(),
                artifact_report.total_deleted(),
                artifact_report.total_unchanged()
            );
        }
        println!();
    }

    if verbosity == VerbosityLevel::Verbose {
        println!("{}", "Files to be pushed:".bold());
        for (idx, entry) in plan.entries.iter().enumerate().take(20) {
            let status = match entry.operation {
                SyncOperation::Unchanged => "unchanged".dimmed(),
                SyncOperation::Modified => "modified".yellow(),
                _ => "new".green(),
            };

            println!(
                "  {}. {} [{}]",
                idx + 1,
                entry.relative_path.display(),
                status
            );
        }
        if plan.entries.len() > 20 {
            println!("  ... and {} more", plan.entries.len() - 20);
        }
        println!();
    }
}

fn print_moves(label: &str, moves: &[(String, String)]) {
    for (encoded, id) in moves {
        println!("  {} {encoded} → {id}", label.cyan());
    }
}

fn build_push_commit_message(session_count: usize, artifact_count: usize) -> String {
    let counted_parts: Vec<String> = [(session_count, "session"), (artifact_count, "artifact")]
        .into_iter()
        .filter(|(count, _)| *count > 0)
        .map(|(count, noun)| match count {
            1 => format!("1 {noun}"),
            _ => format!("{count} {noun}s"),
        })
        .collect();
    let pushed_at = crate::datetime::format_utc(
        time::OffsetDateTime::now_utc(),
        crate::datetime::DATE_SECONDS_UTC,
    );
    if counted_parts.is_empty() {
        return format!("Sync at {pushed_at}");
    }
    format!("Sync {} at {pushed_at}", counted_parts.join(", "))
}

fn push_to_origin(repo: &GitRepo, branch_name: &str) -> Result<()> {
    println!("  {} to remote...", "Pushing".cyan());
    repo.push("origin", branch_name)?;
    println!("  {} Pushed to origin/{}", "✓".green(), branch_name);
    Ok(())
}

#[doc(hidden)]
pub type PushConfirmation = fn() -> Result<bool>;

fn ask_to_push() -> Result<bool> {
    Confirm::new("Push?")
        .with_default(true)
        .prompt()
        .context("Failed to get confirmation")
}

pub fn push_history(
    commit_message: Option<&str>,
    push_remote: bool,
    exclude_attachments: bool,
    interactive: bool,
    verbosity: crate::VerbosityLevel,
) -> Result<PushReport> {
    let asks = interactive && interactive_conflict::is_interactive();
    let confirm = asks.then_some(ask_to_push as PushConfirmation);
    push_history_with_confirmation(
        commit_message,
        push_remote,
        exclude_attachments,
        confirm,
        verbosity,
    )
}

#[doc(hidden)]
pub fn push_history_with_confirmation(
    commit_message: Option<&str>,
    push_remote: bool,
    exclude_attachments: bool,
    confirm: Option<PushConfirmation>,
    verbosity: crate::VerbosityLevel,
) -> Result<PushReport> {
    use crate::VerbosityLevel;

    if verbosity != VerbosityLevel::Quiet {
        println!("{}", "Pushing Claude Code history...".cyan().bold());
    }

    let state = SyncState::load()?;
    let repo = GitRepo::open(&state.sync_repo_path)?;
    let merge_is_unfinished = repo.has_unfinished_merge();
    if merge_is_unfinished {
        anyhow::bail!(
            "The sync repository has a merge an interrupted pull left unfinished. \
             Run `claude-code-sync pull` to settle or undo it first."
        );
    }
    let mut filter = FilterConfig::load()?;
    super::limit_checkout(&repo, &filter)?;

    if exclude_attachments {
        filter.exclude_attachments = true;
    }
    let every_transcript = FilterConfig {
        mapped_projects_only: false,
        ..filter.clone()
    };

    let claude_dir = claude_projects_dir()?;

    let pushes_to_remote = push_remote && state.has_remote;
    let branch_name = if pushes_to_remote {
        repo.checked_out_branch()?
    } else {
        repo.current_branch()?
    };

    println!("  {} conversation sessions...", "Discovering".cyan());
    let home = dirs::home_dir().context("Failed to get home directory")?;
    let encoded_home = crate::project_map::encode_project_path(&home);
    let (mut transcripts, _) = find_transcripts(&claude_dir, &every_transcript);
    let mut other_machines_folders = std::collections::BTreeSet::new();
    transcripts.retain(|transcript| {
        let relative = transcript.strip_prefix(&claude_dir).unwrap_or(transcript);
        let Some((encoded_dir, _)) = crate::project_map::split_project_path(relative) else {
            return true;
        };
        let is_pushed =
            crate::project_map::is_pushed_from_here(&filter, encoded_dir, &encoded_home);
        if !is_pushed {
            other_machines_folders.insert(encoded_dir.to_string());
        }
        is_pushed
    });
    let sessions = summarize_transcripts(&transcripts);
    println!("  {} {} sessions", "Found".green(), sessions.len());
    if !other_machines_folders.is_empty() {
        println!(
            "  {} {} folders named after another machine's home (map one to push it)",
            "Skipped".yellow(),
            other_machines_folders.len()
        );
    }
    if verbosity == VerbosityLevel::Verbose {
        for folder in &other_machines_folders {
            println!("    {}", folder.dimmed());
        }
    }

    if filter.use_project_name_only {
        let collisions = find_colliding_projects(&claude_dir);
        if !collisions.is_empty() {
            println!();
            println!(
                "{}",
                "Warning: Multiple projects map to the same name:"
                    .yellow()
                    .bold()
            );
            for (name, paths) in &collisions {
                println!("  {} -> {} locations:", name.cyan(), paths.len());
                for path in paths.iter().take(3) {
                    let display_path = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("unknown");
                    println!("    - {}", display_path);
                }
                if paths.len() > 3 {
                    println!("    ... and {} more", paths.len() - 3);
                }
            }
            println!();
            println!(
                "{}",
                "Sessions from colliding projects will be merged into the same directory.".yellow()
            );
            println!();
        }
    }

    let projects_dir = state.sync_repo_path.join(&filter.sync_subdirectory);
    let plan = plan_push(&sessions, &claude_dir, &projects_dir, &every_transcript)?;

    if let Some(confirm) = confirm {
        let pending_moves = crate::project_map::pending_mapped_moves(&filter, &projects_dir);
        print_moves("Will move", &pending_moves);
        let preview = crate::artifacts::engine::preview_push_artifacts(
            &claude_home_dir()?,
            &state.sync_repo_path,
            &filter,
        )?;
        print_push_plan(&plan, sessions.len(), &preview, verbosity);
        let confirmed = confirm()?;
        if !confirmed {
            println!("\n{}", "Push cancelled.".yellow());
            return Ok(PushReport::default());
        }
    }

    if filter.enable_lfs {
        if verbosity != VerbosityLevel::Quiet {
            println!("  {} Git LFS...", "Configuring".cyan());
        }
        git::lfs::setup(&state.sync_repo_path, &filter.lfs_patterns)
            .context("Failed to set up Git LFS")?;
    }

    git::attributes::ensure_sync_attributes(&state.sync_repo_path)?;

    fs::create_dir_all(&projects_dir)?;
    let moved = crate::project_map::move_into_mapped_ids(&filter, &projects_dir)?;
    print_moves("Moved", &moved);

    println!("  {} sessions to sync repository...", "Copying".cyan());
    let mut pushed = PushPlan {
        skipped_no_cwd: plan.skipped_no_cwd,
        ..Default::default()
    };
    let mut pushed_conversations: Vec<ConversationSummary> = Vec::new();

    let progress = crate::progress::bar(plan.entries.len(), "Copying sessions");
    for entry in plan.entries.iter().progress_with(progress) {
        let session = &sessions[entry.session_index];
        let dest_path = projects_dir.join(&entry.relative_path);

        let operation = if needs_copy(entry, &dest_path) {
            push_session(session, &dest_path)?
        } else {
            SyncOperation::Unchanged
        };
        pushed.record(PlannedSessionPush {
            operation,
            ..entry.clone()
        });

        let relative_path_str = entry.relative_path.to_string_lossy().to_string();
        match ConversationSummary::new(
            session.session_id.clone(),
            relative_path_str.clone(),
            session.latest_timestamp().map(str::to_string),
            session.message_count(),
            operation,
        ) {
            Ok(summary) => pushed_conversations.push(summary),
            Err(e) => log::warn!("Failed to create summary for {}: {}", relative_path_str, e),
        }
    }
    let added_count = pushed.added;
    let modified_count = pushed.modified;
    let unchanged_count = pushed.unchanged;
    let skipped_no_cwd = pushed.skipped_no_cwd;

    let artifact_report = crate::artifacts::engine::push_artifacts(
        &claude_home_dir()?,
        &state.sync_repo_path,
        &filter,
    )?;
    crate::artifacts::engine::record_synced_hashes(
        &claude_home_dir()?,
        &state.sync_repo_path,
        &filter,
    )?;
    crate::artifacts::engine::ensure_ignore_files(&state.sync_repo_path)?;

    let plan_is_unprinted = confirm.is_none();
    if plan_is_unprinted {
        print_push_plan(&pushed, sessions.len(), &artifact_report, verbosity);
    }

    crate::progress::while_spinning(format!("{} changes...", "Staging".cyan()), || {
        repo.stage_all()?;
        repo.stage_renormalized()?;
        anyhow::Ok(())
    })?;

    let has_changes = repo.has_changes()?;
    if has_changes {
        let commit_before_push = repo.current_commit_hash().ok();

        if let Some(ref hash) = commit_before_push {
            if verbosity != VerbosityLevel::Quiet {
                println!("  {} Recorded commit {} for undo", "✓".green(), &hash[..8]);
            }
        } else if verbosity != VerbosityLevel::Quiet {
            println!(
                "  {} First push - no previous commit to undo to",
                "ℹ".cyan()
            );
        }

        let changed_artifact_count = artifact_report.total_added()
            + artifact_report.total_modified()
            + artifact_report.total_deleted();
        let default_message =
            build_push_commit_message(added_count + modified_count, changed_artifact_count);
        let message = commit_message.unwrap_or(&default_message);

        println!("  {} changes...", "Committing".cyan());
        repo.commit(message)?;
        println!("  {} Committed: {}", "✓".green(), message);

        let mut operation_record = OperationRecord::new(
            OperationType::Push,
            Some(branch_name.clone()),
            pushed_conversations.clone(),
        );

        operation_record.commit_hash = commit_before_push;
        operation_record.artifact_counts = artifact_report.counts.clone();

        match OperationHistory::load_for_update() {
            Ok(mut history) => {
                if let Err(e) = history.add_operation(operation_record) {
                    log::warn!("Failed to save operation to history: {}", e);
                    log::info!("Push completed successfully, but history was not updated.");
                }
            }
            Err(e) => {
                log::warn!(
                    "Failed to load operation history, so this push was not recorded: {e:#}"
                );
            }
        }
    } else {
        println!("  {} No changes to commit", "Note:".yellow());
    }

    let mut remote_push = Ok(());
    if pushes_to_remote {
        let has_unpushed_commits = repo.has_unpushed_commits("origin", &branch_name)?;
        if has_unpushed_commits {
            remote_push = push_to_origin(&repo, &branch_name);
        }
    }

    println!("\n{}", "=== Push Summary ===".bold().cyan());

    let stats_msg = format!(
        "  {} Added    {} Modified    {} Unchanged",
        format!("{added_count}").green(),
        format!("{modified_count}").cyan(),
        format!("{unchanged_count}").dimmed(),
    );
    println!("{stats_msg}");
    println!();

    let mut by_project: HashMap<String, Vec<&ConversationSummary>> = HashMap::new();
    for conv in &pushed_conversations {
        if conv.operation == SyncOperation::Unchanged {
            continue;
        }

        let project = conv
            .project_path
            .split('/')
            .next()
            .unwrap_or("unknown")
            .to_string();
        by_project.entry(project).or_default().push(conv);
    }

    if !by_project.is_empty() {
        println!("{}", "Pushed Conversations:".bold());

        let mut projects: Vec<_> = by_project.keys().collect();
        projects.sort();

        for project in projects {
            let conversations = &by_project[project];
            println!("\n  {} {}/", "Project:".bold(), project.cyan());

            for conv in conversations.iter().take(MAX_CONVERSATIONS_TO_DISPLAY) {
                let operation_str = match conv.operation {
                    SyncOperation::Added => "ADD".green(),
                    SyncOperation::Modified => "MOD".cyan(),
                    SyncOperation::Conflict => "CONFLICT".yellow(),
                    SyncOperation::Unchanged => "---".dimmed(),
                };

                let timestamp_str = conv
                    .timestamp
                    .as_ref()
                    .and_then(|t| t.split('T').next())
                    .unwrap_or("unknown");

                println!(
                    "    {} {} ({}msg, {})",
                    operation_str,
                    conv.project_path,
                    conv.message_count,
                    timestamp_str.dimmed()
                );
            }

            if conversations.len() > MAX_CONVERSATIONS_TO_DISPLAY {
                println!(
                    "    {} ... and {} more conversations",
                    "...".dimmed(),
                    conversations.len() - MAX_CONVERSATIONS_TO_DISPLAY
                );
            }
        }
    }

    super::print_artifact_changes(&artifact_report);

    if let Err(e) = crate::undo::cleanup_old_snapshots(None, false) {
        log::warn!("Failed to cleanup old snapshots: {}", e);
    }

    remote_push.with_context(|| {
        if has_changes {
            format!("Committed locally, but pushing to origin/{branch_name} failed")
        } else {
            format!("Pushing the earlier commits to origin/{branch_name} failed")
        }
    })?;

    if verbosity == VerbosityLevel::Quiet {
        println!("Push complete");
    } else {
        println!("\n{}", "Push complete!".green().bold());
    }

    Ok(PushReport {
        added: added_count,
        modified: modified_count,
        unchanged: unchanged_count,
        skipped_no_cwd,
        artifacts: artifact_report,
    })
}
