use anyhow::{anyhow, Context, Result};
use colored::Colorize;
use indicatif::ProgressIterator;
use inquire::Confirm;
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::conflict::ConflictDetector;
use crate::filter::FilterConfig;
use crate::git::{ConflictChoice, ConflictedFile, GitRepo};
use crate::history::{
    ConversationSummary, OperationHistory, OperationRecord, OperationType, SyncOperation,
};
use crate::interactive_conflict;
use crate::later_timestamps::keep_later_timestamps;
use crate::parser::ConversationSession;
use crate::report::{save_conflict_report, ConflictReport};
use crate::undo::Snapshot;

use super::discovery::{claude_home_dir, claude_projects_dir, discover_sessions, warn_large_files};
use super::state::SyncState;
use super::MAX_CONVERSATIONS_TO_DISPLAY;

fn local_destination(
    remote_session: &ConversationSession,
    remote_projects_dir: &Path,
    claude_dir: &Path,
    filter: &FilterConfig,
) -> Option<PathBuf> {
    let remote_relative = remote_session
        .file_path
        .strip_prefix(remote_projects_dir)
        .ok()?;
    let (repo_project_dir, inside_project) =
        crate::project_map::split_project_path(remote_relative)?;
    let local_project_dir =
        crate::project_map::local_project_dir(filter, claude_dir, repo_project_dir)?;

    Some(local_project_dir.join(inside_project))
}

fn settle_conflict(
    file: &ConflictedFile,
    can_ask: bool,
    filter: &FilterConfig,
) -> Result<ConflictChoice> {
    let later_dates_merged = match (&file.local, &file.remote) {
        (Some(local), Some(remote)) => keep_later_timestamps(local, remote),
        _ => None,
    };
    if let Some(merged) = later_dates_merged {
        println!("  {} {}: kept the later dates", "✓".green(), file.path);
        return Ok(ConflictChoice::WriteMerged(merged));
    }

    let is_transcript = file.path.ends_with(".jsonl");
    let kept_side = match (&file.local, &file.remote) {
        (Some(_), None) if is_transcript => Some(ConflictChoice::KeepLocal),
        (None, Some(_)) if is_transcript => Some(ConflictChoice::TakeRemote),
        _ => None,
    };
    if let Some(choice) = kept_side {
        println!(
            "  {} {}: kept the side that still has the transcript",
            "✓".green(),
            file.path
        );
        return Ok(choice);
    }

    if !can_ask {
        return Ok(ConflictChoice::AbortMerge);
    }
    crate::merge_tool::resolve_conflict(&filter.merge_tool, filter.prefer_merge_tool, file)
}

const PARTIAL_PULL_UNDO_HINT: &str =
    "The pull stopped partway. Run `claude-code-sync undo pull` to undo what it wrote.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PullOutcome {
    Pulled,
    Declined,
}

pub(crate) type PullConfirmation<'a> = Option<&'a dyn Fn() -> Result<bool>>;

fn ask_to_pull() -> Result<bool> {
    Confirm::new("Pull?")
        .with_default(true)
        .prompt()
        .context("Failed to get confirmation")
}

pub(crate) fn terminal_confirmation(interactive: bool) -> PullConfirmation<'static> {
    let can_ask = interactive && interactive_conflict::is_interactive();
    can_ask.then_some(&ask_to_pull as &dyn Fn() -> Result<bool>)
}

struct SavedSnapshot {
    snapshot: Snapshot,
    path: PathBuf,
}

fn save_snapshot_before_writing(files_to_snapshot: &[PathBuf]) -> Result<SavedSnapshot> {
    warn_large_files(files_to_snapshot);

    let snapshot = Snapshot::create(OperationType::Pull, files_to_snapshot.iter(), None)
        .context("Failed to create snapshot before pull")?;
    let path = snapshot
        .save_to_disk(None)
        .context("Failed to save the snapshot before pull; nothing was written to ~/.claude")?;

    Ok(SavedSnapshot { snapshot, path })
}

fn save_pull_result(
    saved: SavedSnapshot,
    created_paths: Vec<String>,
    verbosity: crate::VerbosityLevel,
) -> Result<()> {
    let SavedSnapshot { mut snapshot, path } = saved;
    snapshot
        .record_pull_result(created_paths)
        .context("Failed to record the files the pull wrote")?;
    snapshot
        .save_to_disk(path.parent())
        .context("Failed to save snapshot to disk")?;

    if verbosity != crate::VerbosityLevel::Quiet {
        println!(
            "  {} Snapshot created: {} ({} files saved, {} created by this pull)",
            "✓".green(),
            path.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| path.display().to_string()),
            snapshot.files.len(),
            snapshot.deleted_files.len()
        );
    }

    Ok(())
}

fn add_to_history(operation_record: OperationRecord) {
    let mut history = match OperationHistory::load_for_update() {
        Ok(history) => history,
        Err(error) => {
            log::warn!(
                "Failed to load the operation history, so this pull is not recorded: {error:#}"
            );
            return;
        }
    };

    if let Err(error) = history.add_operation(operation_record) {
        log::warn!("Failed to record this pull in the operation history: {error:#}");
    }
}

fn record_pull(
    saved_snapshot: Option<SavedSnapshot>,
    created_paths: Vec<String>,
    mut operation_record: OperationRecord,
    verbosity: crate::VerbosityLevel,
) -> Result<()> {
    operation_record.snapshot_path = saved_snapshot.as_ref().map(|saved| saved.path.clone());
    let saved_result = saved_snapshot
        .map(|saved| save_pull_result(saved, created_paths, verbosity))
        .transpose();

    add_to_history(operation_record);

    saved_result.map(|_| ())
}

fn undo_merge(repo: &GitRepo, repo_path: &Path, head_before_merge: &str) -> Result<()> {
    let current_head = repo.current_commit_hash()?;
    let merged = current_head != head_before_merge;
    if !merged {
        return Ok(());
    }

    let output = crate::git::build_git_command()
        .args(["reset", "--keep", "--quiet", head_before_merge])
        .current_dir(repo_path)
        .output()
        .context("Failed to run 'git reset'")?;
    if !output.status.success() {
        return Err(anyhow!(
            "Failed to reset the sync repository to {head_before_merge}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }

    Ok(())
}

fn read_undiscovered_locals<'a>(
    destinations: impl Iterator<Item = &'a Path>,
    discovered: &HashMap<&Path, &ConversationSession>,
) -> Vec<ConversationSession> {
    destinations
        .filter(|destination| !discovered.contains_key(destination))
        .filter(|destination| destination.exists())
        .filter_map(
            |destination| match ConversationSession::from_file(destination) {
                Ok(session) => Some(session),
                Err(error) => {
                    log::warn!(
                        "Kept {} as it is; failed to read it to merge the remote copy: {error:#}",
                        destination.display()
                    );
                    None
                }
            },
        )
        .collect()
}

enum CreatedTranscript {
    Created,
    MergedIntoOneThatAppeared { before_merge: Vec<u8> },
    KeptOneThatAppeared,
}

fn merge_into_appeared_transcript(
    remote: &ConversationSession,
    destination: &Path,
) -> Result<Vec<u8>> {
    let remote_lines = remote.load_entries()?;
    let before_merge = std::fs::read(destination)
        .with_context(|| format!("Failed to read {}", destination.display()))?;
    crate::parser::write_entries_to_file(destination, &remote_lines)?;
    Ok(before_merge)
}

fn create_transcript(
    remote: &ConversationSession,
    destination: &Path,
) -> Result<CreatedTranscript> {
    let parent = destination
        .parent()
        .with_context(|| format!("No parent directory for {}", destination.display()))?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("Failed to create directory: {}", parent.display()))?;

    let mut source = std::fs::File::open(&remote.file_path)
        .with_context(|| format!("Failed to open file: {}", remote.file_path.display()))?;
    let permissions = source
        .metadata()
        .with_context(|| {
            format!(
                "Failed to read permissions for {}",
                remote.file_path.display()
            )
        })?
        .permissions();
    let mut staged = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("Failed to create a temp file in {}", parent.display()))?;
    std::io::copy(&mut source, &mut staged).with_context(|| {
        format!(
            "Failed to copy {} to {}",
            remote.file_path.display(),
            destination.display()
        )
    })?;
    std::fs::set_permissions(staged.path(), permissions)?;

    match staged.persist_noclobber(destination) {
        Ok(_) => return Ok(CreatedTranscript::Created),
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => {
            return Err(error.error)
                .with_context(|| format!("Failed to create {}", destination.display()))
        }
    }
    let merged = merge_into_appeared_transcript(remote, destination);
    match merged {
        Ok(before_merge) => Ok(CreatedTranscript::MergedIntoOneThatAppeared { before_merge }),
        Err(error) => {
            log::warn!(
                "Kept {} as it is; it appeared during the pull and failed to merge the remote copy: {error:#}",
                destination.display()
            );
            Ok(CreatedTranscript::KeptOneThatAppeared)
        }
    }
}

pub fn pull_history(
    fetch_remote: bool,
    interactive: bool,
    verbosity: crate::VerbosityLevel,
) -> Result<PullOutcome> {
    pull_history_confirmed_by(
        fetch_remote,
        interactive,
        verbosity,
        terminal_confirmation(interactive),
    )
}

pub(crate) fn pull_history_confirmed_by(
    fetch_remote: bool,
    interactive: bool,
    verbosity: crate::VerbosityLevel,
    confirm_pull: PullConfirmation,
) -> Result<PullOutcome> {
    use crate::VerbosityLevel;

    if verbosity != VerbosityLevel::Quiet {
        println!("{}", "Pulling Claude Code history...".cyan().bold());
    }

    let state = SyncState::load()?;
    let repo = GitRepo::open(&state.sync_repo_path)?;
    let filter = FilterConfig::load()?;
    super::limit_checkout(&repo, &filter)?;
    let claude_dir = claude_projects_dir()?;

    let fetches_remote = fetch_remote && state.has_remote;
    let branch_name = if fetches_remote {
        repo.checked_out_branch()?
    } else {
        repo.current_branch()?
    };

    super::commit_sync_attributes(&repo, &state.sync_repo_path)?;
    let head_before_merge = repo.current_commit_hash().ok();

    if fetches_remote {
        println!("  {} from remote...", "Fetching".cyan());

        let resolve_conflict = |file: &ConflictedFile| {
            let can_ask = interactive_conflict::is_interactive();
            settle_conflict(file, can_ask, &filter)
        };
        repo.pull("origin", &branch_name, &resolve_conflict)
            .context(
                "Nothing was merged into ~/.claude. Pull again in a terminal to choose \
                 a version of each file both machines changed, or fix the remote — or \
                 run `claude-code-sync pull --fetch-remote false` to merge only what is \
                 already in the local sync repository.",
            )?;
        println!("  {} Pulled from origin/{}", "✓".green(), branch_name);

        super::commit_sync_attributes(&repo, &state.sync_repo_path)?;
    }

    println!("  {} local sessions...", "Discovering".cyan());
    let local_sessions = discover_sessions(&claude_dir, &filter)?;
    println!(
        "  {} {} local sessions",
        "Found".green(),
        local_sessions.len()
    );

    let remote_projects_dir = state.sync_repo_path.join(&filter.sync_subdirectory);
    println!("  {} remote sessions...", "Discovering".cyan());
    let remote_sessions = discover_sessions(&remote_projects_dir, &filter)?;
    println!(
        "  {} {} remote sessions",
        "Found".green(),
        remote_sessions.len()
    );

    if verbosity != VerbosityLevel::Quiet {
        println!("  {} conflicts...", "Detecting".cyan());
    }
    let remote_destinations: Vec<(&ConversationSession, PathBuf)> = remote_sessions
        .iter()
        .filter_map(|remote| {
            let destination =
                local_destination(remote, &remote_projects_dir, &claude_dir, &filter)?;
            Some((remote, destination))
        })
        .collect();
    let discovered_by_path: HashMap<&Path, &ConversationSession> = local_sessions
        .iter()
        .map(|session| (session.file_path.as_path(), session))
        .collect();
    let undiscovered_locals = read_undiscovered_locals(
        remote_destinations
            .iter()
            .map(|(_, destination)| destination.as_path()),
        &discovered_by_path,
    );
    let local_by_path: HashMap<&Path, &ConversationSession> = local_sessions
        .iter()
        .chain(&undiscovered_locals)
        .map(|session| (session.file_path.as_path(), session))
        .collect();
    let paired: Vec<(&ConversationSession, &ConversationSession)> = remote_destinations
        .iter()
        .filter_map(|(remote, destination)| {
            let local = local_by_path.get(destination.as_path())?;
            Some((*local, *remote))
        })
        .collect();

    let mut detector = ConflictDetector::new();
    detector.detect(&paired);

    let mut artifact_plan =
        crate::artifacts::engine::plan_pull(&claude_home_dir()?, &state.sync_repo_path, &filter)?;
    artifact_plan.can_ask = interactive_conflict::is_interactive();

    let transcripts_to_create: HashSet<&Path> = remote_destinations
        .iter()
        .map(|(_, destination)| destination.as_path())
        .filter(|destination| !destination.exists())
        .collect();

    let mut created_paths = artifact_plan.created_paths();
    created_paths.extend(
        transcripts_to_create
            .iter()
            .map(|path| path.to_string_lossy().to_string()),
    );

    let merges_conflicts = detector.has_conflicts();
    let writes_artifacts = !artifact_plan.is_empty();
    let creates_transcripts = !transcripts_to_create.is_empty();
    let writes_anything = merges_conflicts || writes_artifacts || creates_transcripts;

    if verbosity != VerbosityLevel::Quiet {
        println!();
        println!("{}", "Pull Summary:".bold().cyan());
        println!("  {} Local sessions: {}", "•".cyan(), local_sessions.len());
        println!(
            "  {} Remote sessions: {}",
            "•".cyan(),
            remote_sessions.len()
        );
        println!();
    }

    if verbosity == VerbosityLevel::Verbose {
        println!("{}", "Remote sessions to be pulled:".bold());
        for (idx, session) in remote_sessions.iter().enumerate().take(20) {
            let relative_path = session
                .file_path
                .strip_prefix(&remote_projects_dir)
                .unwrap_or(&session.file_path);

            println!(
                "  {}. {} ({} messages)",
                idx + 1,
                relative_path.display(),
                session.message_count()
            );
        }
        if remote_sessions.len() > 20 {
            println!("  ... and {} more", remote_sessions.len() - 20);
        }
        println!();
    }

    if let Some(confirm) = confirm_pull {
        let confirmed = confirm()?;
        if !confirmed {
            if let Some(head) = &head_before_merge {
                undo_merge(&repo, &state.sync_repo_path, head)?;
            }
            println!("\n{}", "Pull cancelled.".yellow());
            return Ok(PullOutcome::Declined);
        }
    }

    let mut saved_snapshot = if writes_anything {
        let mut files_to_snapshot: Vec<PathBuf> = detector
            .conflicts()
            .iter()
            .map(|c| c.local_file.clone())
            .collect();
        files_to_snapshot.extend(artifact_plan.paths_to_snapshot());

        println!(
            "  {} snapshot of {} files to be modified ({} to be created)...",
            "Creating".cyan(),
            files_to_snapshot.len(),
            created_paths.len()
        );

        let mut saved = save_snapshot_before_writing(&files_to_snapshot)?;
        for conflict in detector.conflicts() {
            saved
                .snapshot
                .record_remote_transcript(&conflict.local_file, &conflict.remote_file)?;
        }
        for (local_file, remote) in artifact_plan.line_merged_remote_copies()? {
            saved.snapshot.record_remote_lines(&local_file, &remote);
        }
        Some(saved)
    } else {
        println!("  {} No conflicts - skipping snapshot", "✓".green());
        None
    };

    let mut affected_conversations: Vec<ConversationSummary> = Vec::new();
    let mut added_count = 0;
    let mut modified_count = 0;
    let mut unchanged_count = 0;
    let mut skipped_no_local_match = 0;

    let mut write_pull = || -> Result<crate::artifacts::engine::ArtifactReport> {
        if detector.has_conflicts() {
            println!(
                "  {} {} conflicts detected",
                "!".yellow(),
                detector.conflict_count()
            );

            println!("  {} smart merge...", "Attempting".cyan());

            let remote_by_path: HashMap<&Path, &ConversationSession> = remote_sessions
                .iter()
                .map(|session| (session.file_path.as_path(), session))
                .collect();

            let mut smart_merge_success_count = 0;
            let mut smart_merge_failed_conflicts = Vec::new();

            for conflict in detector.conflicts_mut() {
                if let (Some(local_session), Some(remote_session)) = (
                    local_by_path.get(conflict.local_file.as_path()),
                    remote_by_path.get(conflict.remote_file.as_path()),
                ) {
                    match conflict.smart_merge_into_local_file(local_session, remote_session) {
                        Ok(()) => {
                            smart_merge_success_count += 1;
                            if let crate::conflict::ConflictResolution::SmartMerge { ref stats } =
                                conflict.resolution
                            {
                                println!(
                                "  {} Smart merged {} ({} local + {} remote = {} total, {} branches)",
                                "✓".green(),
                                conflict.session_id,
                                stats.local_messages,
                                stats.remote_messages,
                                stats.merged_messages,
                                stats.branches_detected
                            );
                            }
                        }
                        Err(e) if e.is::<crate::parser::TranscriptBusy>() => {
                            println!(
                                "  {} {}: deferred, the next sync merges it",
                                "!".yellow(),
                                conflict.local_file.display()
                            );
                            conflict.merge_error = Some(format!("{e:#}"));
                        }
                        Err(e) => {
                            log::warn!("Smart merge failed for {}: {}", conflict.session_id, e);
                            log::info!("Falling back to manual resolution...");
                            conflict.merge_error = Some(format!("{e:#}"));
                            smart_merge_failed_conflicts.push(conflict.clone());
                        }
                    }
                }
            }

            println!(
                "  {} Successfully smart merged {}/{} conflicts",
                "✓".green(),
                smart_merge_success_count,
                detector.conflict_count()
            );

            let renames = if !smart_merge_failed_conflicts.is_empty() {
                println!(
                    "  {} {} conflicts require manual resolution",
                    "!".yellow(),
                    smart_merge_failed_conflicts.len()
                );

                let use_interactive = crate::interactive_conflict::is_interactive();

                if use_interactive {
                    println!(
                        "\n{} Running in interactive mode for remaining conflicts",
                        "→".cyan()
                    );

                    let resolution_result =
                        crate::interactive_conflict::resolve_conflicts_interactive(
                            &mut smart_merge_failed_conflicts,
                        )
                        .with_context(|| {
                            format!(
                                "Already smart merged {smart_merge_success_count} of {} conflicts",
                                detector.conflict_count()
                            )
                        })?;

                    crate::interactive_conflict::apply_resolutions(
                        &resolution_result,
                        &remote_sessions,
                        &remote_projects_dir,
                    )?
                } else {
                    println!(
                        "\n{} Using automatic conflict resolution (keep both versions)",
                        "→".cyan()
                    );

                    let mut renames = Vec::new();

                    println!("\n{}", "Conflict Resolution:".yellow().bold());
                    for conflict in &smart_merge_failed_conflicts {
                        let saved_copy = crate::interactive_conflict::save_new_remote_copy(
                            conflict,
                            &remote_sessions,
                        )?;
                        if let Some(renamed_path) = saved_copy {
                            println!(
                                "  {} remote version saved as: {}",
                                "→".yellow(),
                                crate::interactive_conflict::describe_conflict_copy(&renamed_path)
                                    .cyan()
                            );

                            renames.push((conflict.remote_file.clone(), renamed_path));
                        }
                    }

                    renames
                }
            } else {
                Vec::new()
            };

            created_paths.extend(
                renames
                    .iter()
                    .map(|(_, renamed_path)| renamed_path.to_string_lossy().to_string()),
            );

            for (original_path, renamed_path) in &renames {
                let relative_path =
                    crate::interactive_conflict::describe_conflict_copy(renamed_path);

                if let Some(session) = remote_sessions
                    .iter()
                    .find(|s| s.file_path == *original_path)
                {
                    match ConversationSummary::new(
                        session.session_id.clone(),
                        relative_path.clone(),
                        session.latest_timestamp().map(str::to_string),
                        session.message_count(),
                        SyncOperation::Conflict,
                    ) {
                        Ok(summary) => affected_conversations.push(summary),
                        Err(e) => log::warn!(
                            "Failed to create summary for conflict {}: {}",
                            relative_path,
                            e
                        ),
                    }
                }
            }

            println!(
                "\n{} View details with: claude-code-sync report",
                "Hint:".cyan()
            );
        } else {
            println!("  {} No conflicts detected", "✓".green());
        }

        println!("  {} non-conflicting sessions...", "Merging".cyan());
        let mut merged_count = 0;
        let mut skipped_by_project = crate::project_map::SkippedByProject::new();
        let mut created_by_this_pull: HashSet<PathBuf> = HashSet::new();

        let progress = crate::progress::bar(remote_sessions.len(), "Merging sessions");
        for remote_session in remote_sessions.iter().progress_with(progress) {
            let remote_relative = remote_session
                .file_path
                .strip_prefix(&remote_projects_dir)
                .unwrap_or(&remote_session.file_path);

            let destination =
                local_destination(remote_session, &remote_projects_dir, &claude_dir, &filter);
            let Some(dest_path) = destination else {
                match crate::project_map::split_project_path(remote_relative) {
                    Some((repo_project_dir, _)) => {
                        skipped_no_local_match += 1;
                        skipped_by_project
                            .entry(repo_project_dir.to_string())
                            .or_default()
                            .push(remote_session.file_path.clone());
                    }
                    None => log::warn!(
                        "Skipping {} (not a transcript inside a project directory)",
                        remote_session.file_path.display()
                    ),
                }
                continue;
            };

            if detector
                .conflicts()
                .iter()
                .any(|conflict| conflict.local_file == dest_path)
            {
                continue;
            }

            let relative_path_for_tracking = dest_path
                .strip_prefix(&claude_dir)
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|_| remote_relative.to_path_buf());

            let operation = if local_by_path.contains_key(dest_path.as_path()) {
                unchanged_count += 1;
                SyncOperation::Unchanged
            } else if transcripts_to_create.contains(dest_path.as_path()) {
                let created = create_transcript(remote_session, &dest_path)?;
                if matches!(created, CreatedTranscript::Created) {
                    created_by_this_pull.insert(dest_path.clone());
                }
                let appeared_on_its_own = !created_by_this_pull.contains(&dest_path);
                if appeared_on_its_own {
                    let appeared_path = dest_path.to_string_lossy();
                    created_paths.retain(|path| *path != appeared_path);
                }
                let operation = match created {
                    CreatedTranscript::Created => {
                        added_count += 1;
                        SyncOperation::Added
                    }
                    CreatedTranscript::MergedIntoOneThatAppeared { before_merge } => {
                        let snapshot_to_undo_from = saved_snapshot
                            .as_mut()
                            .filter(|_| appeared_on_its_own)
                            .map(|saved| &mut saved.snapshot);
                        if let Some(snapshot) = snapshot_to_undo_from {
                            snapshot.record_transcript_that_appeared(
                                &dest_path,
                                before_merge,
                                &remote_session.file_path,
                            )?;
                        }
                        modified_count += 1;
                        SyncOperation::Modified
                    }
                    CreatedTranscript::KeptOneThatAppeared => continue,
                };
                merged_count += 1;
                operation
            } else {
                continue;
            };

            let relative_path_str = relative_path_for_tracking.to_string_lossy().to_string();
            match ConversationSummary::new(
                remote_session.session_id.clone(),
                relative_path_str.clone(),
                remote_session.latest_timestamp().map(str::to_string),
                remote_session.message_count(),
                operation,
            ) {
                Ok(summary) => affected_conversations.push(summary),
                Err(e) => log::warn!("Failed to create summary for {}: {}", relative_path_str, e),
            }
        }

        println!("  {} Merged {} sessions", "✓".green(), merged_count);

        crate::project_map::merge_skipped(
            &mut skipped_by_project,
            &artifact_plan.unmapped_projects,
        );
        for line in crate::project_map::skipped_project_warnings(
            &skipped_by_project,
            filter.warn_each_skipped_file,
        ) {
            log::warn!("{line}");
        }

        let artifact_report = crate::artifacts::engine::apply_pull(&artifact_plan, interactive)?;
        crate::artifacts::engine::record_synced_hashes(
            &claude_home_dir()?,
            &state.sync_repo_path,
            &filter,
        )?;
        if !artifact_plan.is_empty() {
            println!(
                "  {} Artifacts: {} created, {} overwritten locally, {} deleted locally",
                "✓".green(),
                artifact_report.total_added(),
                artifact_report.total_modified(),
                artifact_report.total_deleted()
            );
            if artifact_report.total_modified() > 0 || artifact_report.total_deleted() > 0 {
                println!("    {}", "Undo with: claude-code-sync undo pull".dimmed());
            }
        }

        Ok(artifact_report)
    };
    let written = write_pull();
    let undo_available = saved_snapshot.is_some();

    let mut operation_record = OperationRecord::new(
        OperationType::Pull,
        Some(branch_name.clone()),
        affected_conversations.clone(),
    );
    if let Ok(report) = &written {
        operation_record.artifact_counts = report.counts.clone();
    }

    let recorded = record_pull(saved_snapshot, created_paths, operation_record, verbosity);
    let conflict_report = ConflictReport::from_conflicts(detector.conflicts());
    let report_saved = save_conflict_report(&conflict_report);

    let artifact_report = match written {
        Ok(report) => report,
        Err(error) => {
            if let Err(record_error) = recorded {
                log::warn!("{record_error:#}");
            }
            if let Err(report_error) = report_saved {
                log::warn!("{report_error:#}");
            }
            if undo_available {
                return Err(error.context(PARTIAL_PULL_UNDO_HINT));
            }
            return Err(error);
        }
    };
    recorded?;
    report_saved?;

    println!("\n{}", "=== Pull Summary ===".bold().cyan());

    let conflict_count = detector.conflict_count();
    let stats_msg = format!(
        "  {} Added    {} Modified    {} Conflicts    {} Unchanged",
        format!("{added_count}").green(),
        format!("{modified_count}").cyan(),
        format!("{conflict_count}").yellow(),
        format!("{unchanged_count}").dimmed(),
    );
    println!("{stats_msg}");
    if skipped_no_local_match > 0 {
        println!(
            "  {} Skipped sessions (no local match): {}",
            "!".yellow(),
            skipped_no_local_match
        );
    }
    if !artifact_report.counts.is_empty() || artifact_plan.unchanged > 0 {
        println!(
            "  {} Artifacts: {} added, {} modified, {} deleted, {} unchanged",
            "•".cyan(),
            artifact_report.total_added(),
            artifact_report.total_modified(),
            artifact_report.total_deleted(),
            artifact_plan.unchanged
        );
    }
    println!();

    let mut by_project: HashMap<String, Vec<&ConversationSummary>> = HashMap::new();
    for conv in &affected_conversations {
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
        println!("{}", "Affected Conversations:".bold());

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

    println!("\n{}", "Pull complete!".green().bold());

    if let Err(e) = crate::undo::cleanup_old_snapshots(None, false) {
        log::warn!("Failed to cleanup old snapshots: {}", e);
    }

    Ok(PullOutcome::Pulled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conflicted(local: Option<&str>, remote: Option<&str>) -> ConflictedFile {
        conflicted_at("artifacts/plugins/known_marketplaces.json", local, remote)
    }

    fn conflicted_at(path: &str, local: Option<&str>, remote: Option<&str>) -> ConflictedFile {
        ConflictedFile {
            path: path.to_string(),
            base: None,
            local: local.map(|text| text.as_bytes().to_vec()),
            remote: remote.map(|text| text.as_bytes().to_vec()),
        }
    }

    #[test]
    fn a_transcript_deleted_on_one_side_keeps_the_side_that_changed_it() {
        let filter = FilterConfig::default();
        let transcript = "projects/-work-alpha/s1.jsonl";
        let cases = [
            (
                "deleted remotely",
                conflicted_at(transcript, Some("{\"uuid\":\"2\"}"), None),
                ConflictChoice::KeepLocal,
            ),
            (
                "deleted locally",
                conflicted_at(transcript, None, Some("{\"uuid\":\"2\"}")),
                ConflictChoice::TakeRemote,
            ),
        ];

        for (name, file, expected) in cases {
            let choice = settle_conflict(&file, false, &filter).unwrap();
            assert_eq!(choice, expected, "{name}");
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_pull_is_recorded_with_its_snapshot_when_finishing_the_snapshot_fails() {
        let config_dir = tempfile::TempDir::new().unwrap();
        let previous_config_dir = std::env::var("CLAUDE_CODE_SYNC_CONFIG_DIR").ok();
        std::env::set_var("CLAUDE_CODE_SYNC_CONFIG_DIR", config_dir.path());
        let merged_file = config_dir.path().join("s1.jsonl");
        std::fs::write(&merged_file, "{}\n").unwrap();
        let saved = save_snapshot_before_writing(std::slice::from_ref(&merged_file)).unwrap();
        let snapshot_path = saved.path.clone();
        std::fs::remove_file(&merged_file).unwrap();
        std::fs::create_dir(&merged_file).unwrap();

        let recorded = record_pull(
            Some(saved),
            Vec::new(),
            OperationRecord::new(OperationType::Pull, None, Vec::new()),
            crate::VerbosityLevel::Quiet,
        );

        let history = OperationHistory::load().unwrap();
        let last_pull = history.get_last_operation_by_type(OperationType::Pull);
        match previous_config_dir {
            Some(value) => std::env::set_var("CLAUDE_CODE_SYNC_CONFIG_DIR", value),
            None => std::env::remove_var("CLAUDE_CODE_SYNC_CONFIG_DIR"),
        }
        assert!(recorded.is_err());
        assert_eq!(
            last_pull.and_then(|record| record.snapshot_path.clone()),
            Some(snapshot_path.clone())
        );
        assert!(snapshot_path.exists());
    }

    #[test]
    #[serial_test::serial]
    fn a_transcript_created_locally_during_the_pull_keeps_its_lines() {
        let root = tempfile::TempDir::new().unwrap();
        let directory_env_vars = [
            "HOME",
            "CLAUDE_CODE_SYNC_CLAUDE_DIR",
            "CLAUDE_CODE_SYNC_CONFIG_DIR",
        ];
        let saved_env: Vec<(&str, Option<String>)> = directory_env_vars
            .iter()
            .map(|name| (*name, std::env::var(name).ok()))
            .collect();
        let claude = root.path().join("claude");
        let config = root.path().join("cfg");
        std::env::set_var("HOME", root.path());
        std::env::set_var("CLAUDE_CODE_SYNC_CLAUDE_DIR", &claude);
        std::env::set_var("CLAUDE_CODE_SYNC_CONFIG_DIR", &config);

        let transcript = "projects/-work-alpha/s1.jsonl";
        let remote_line = "{\"type\":\"user\",\"uuid\":\"r1\",\"sessionId\":\"s1\"}\n";
        let local_line = "{\"type\":\"user\",\"uuid\":\"l1\",\"sessionId\":\"s1\"}\n";
        let repo_path = root.path().join("repo");
        let repo = GitRepo::init(&repo_path).unwrap();
        let remote_file = repo_path.join(transcript);
        std::fs::create_dir_all(remote_file.parent().unwrap()).unwrap();
        std::fs::write(&remote_file, remote_line).unwrap();
        repo.stage_all().unwrap();
        repo.commit("remote transcript").unwrap();

        std::fs::create_dir_all(config.join("claude-code-sync")).unwrap();
        crate::sync::MultiRepoState::new_default_repo(repo_path.clone(), false)
            .save_to(&config.join("claude-code-sync/state.json"))
            .unwrap();
        let filter = FilterConfig {
            mapped_projects_only: false,
            ..Default::default()
        };
        std::fs::write(
            config.join("claude-code-sync/config.toml"),
            toml::to_string_pretty(&filter).unwrap(),
        )
        .unwrap();

        let local_transcript = claude.join(transcript);
        let create_locally = || -> Result<bool> {
            std::fs::create_dir_all(local_transcript.parent().unwrap())?;
            std::fs::write(&local_transcript, local_line)?;
            Ok(true)
        };

        let pulled = pull_history_confirmed_by(
            false,
            false,
            crate::VerbosityLevel::Quiet,
            Some(&create_locally),
        );

        let local_after = std::fs::read_to_string(&local_transcript).unwrap();
        let undone = crate::undo::undo_pull(None, None);
        let local_after_undo = std::fs::read_to_string(&local_transcript).unwrap();
        for (name, value) in saved_env {
            match value {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        pulled.unwrap();
        assert_eq!(local_after, format!("{local_line}{remote_line}"));
        undone.unwrap();
        assert_eq!(local_after_undo, local_line);
    }

    #[test]
    fn a_conflict_settles_without_asking_only_when_the_dates_alone_differ() {
        let filter = FilterConfig::default();
        let cases = [
            (
                "dates alone differ",
                conflicted(
                    Some("\"lastUpdated\": \"2026-10-01T06:00:01.741Z\""),
                    Some("\"lastUpdated\": \"2026-10-01T06:50:50.567Z\""),
                ),
                ConflictChoice::WriteMerged(
                    b"\"lastUpdated\": \"2026-10-01T06:50:50.567Z\"".to_vec(),
                ),
            ),
            (
                "content differs too",
                conflicted(
                    Some("a 2026-10-01T06:00:01Z"),
                    Some("b 2026-10-01T06:00:02Z"),
                ),
                ConflictChoice::AbortMerge,
            ),
            (
                "deleted on one side",
                conflicted(Some("a"), None),
                ConflictChoice::AbortMerge,
            ),
        ];

        for (name, file, expected) in cases {
            let choice = settle_conflict(&file, false, &filter).unwrap();
            assert_eq!(choice, expected, "{name}");
        }
    }
}
