use anyhow::{bail, Context, Result};
use indicatif::ParallelProgressIterator;
use rayon::prelude::*;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use time::{Duration, OffsetDateTime};

use crate::git::GitRepo;
use crate::sync::summary_cache::SummaryCache;

pub const MINIMUM_RETENTION_DAYS: u32 = 30;

pub const DEFAULT_RETENTION_DAYS: u32 = 180;

pub const CLAUDE_CODE_DEFAULT_RETENTION_DAYS: u32 = 30;

#[derive(Debug, Clone)]
pub struct PurgeTarget {
    pub session_id: String,
    pub last_activity: OffsetDateTime,
    pub age_days: i64,
    pub paths: Vec<PathBuf>,
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub struct PurgePlan {
    pub retention_days: u32,
    pub cutoff: Option<OffsetDateTime>,
    pub targets: Vec<PurgeTarget>,
    pub undated: usize,
    pub unreadable: usize,
    pub unsynced: usize,
}

impl PurgePlan {
    pub fn is_empty(&self) -> bool {
        self.targets.is_empty()
    }

    pub fn total_bytes(&self) -> u64 {
        self.targets.iter().map(|t| t.bytes).sum()
    }

    pub fn oldest_age_days(&self) -> i64 {
        self.targets.iter().map(|t| t.age_days).max().unwrap_or(0)
    }
}

#[derive(Debug, Default)]
pub struct PurgeReport {
    pub sessions: usize,
    pub files: usize,
    pub bytes: u64,
    pub failures: Vec<String>,
}

pub fn retention_days(claude_dir: &Path, configured: Option<u32>) -> u32 {
    match configured {
        Some(days) if days < MINIMUM_RETENTION_DAYS => {
            log::warn!(
                "Purge window of {days} days is below the {MINIMUM_RETENTION_DAYS}-day minimum; \
                 using {MINIMUM_RETENTION_DAYS}"
            );
            MINIMUM_RETENTION_DAYS
        }
        Some(days) => days,
        None => DEFAULT_RETENTION_DAYS.max(claude_code_retention_days(claude_dir)),
    }
}

fn claude_code_retention_days(claude_dir: &Path) -> u32 {
    let configured = ["settings.json", "settings.local.json"]
        .into_iter()
        .filter_map(|name| std::fs::read_to_string(claude_dir.join(name)).ok())
        .filter_map(|text| serde_json::from_str::<Value>(&text).ok())
        .filter_map(|settings| {
            settings
                .get("cleanupPeriodDays")
                .and_then(Value::as_u64)
                .filter(|days| *days > 0)
        })
        .map(|days| u32::try_from(days).unwrap_or(u32::MAX))
        .max();

    configured.unwrap_or(CLAUDE_CODE_DEFAULT_RETENTION_DAYS)
}

#[derive(Default)]
struct SessionCopies {
    last_activity: Option<OffsetDateTime>,
    undatable: bool,
    paths: Vec<PathBuf>,
    local_transcripts: Vec<PathBuf>,
    bytes: u64,
}

#[derive(Debug, PartialEq, Eq, Hash)]
enum EntryKey {
    Uuid(String),
    Content(String),
}

#[derive(Default)]
struct CommittedTranscripts {
    projects_dir: PathBuf,
    by_session_path: HashMap<PathBuf, Vec<String>>,
}

impl CommittedTranscripts {
    fn read(projects_dir: &Path) -> Self {
        let listing = match git_output(
            projects_dir,
            &["ls-tree", "-r", "-z", "--name-only", "HEAD"],
        ) {
            Ok(listing) => listing,
            Err(error) => {
                log::debug!(
                    "No committed transcripts under {}: {error:#}",
                    projects_dir.display()
                );
                return Self::default();
            }
        };

        let mut by_session_path: HashMap<PathBuf, Vec<String>> = HashMap::new();
        let listing = String::from_utf8_lossy(&listing);
        let committed_transcripts = listing
            .split('\0')
            .filter(|committed_path| committed_path.ends_with(".jsonl"));
        for committed_path in committed_transcripts {
            let Some(session_path) = path_inside_project(Path::new(committed_path)) else {
                continue;
            };
            by_session_path
                .entry(session_path)
                .or_default()
                .push(committed_path.to_string());
        }

        Self {
            projects_dir: projects_dir.to_path_buf(),
            by_session_path,
        }
    }

    fn holds_all(&self, local_projects_dir: &Path, local_transcripts: &[PathBuf]) -> bool {
        local_transcripts
            .iter()
            .all(|transcript| self.holds(local_projects_dir, transcript))
    }

    fn holds(&self, local_projects_dir: &Path, transcript: &Path) -> bool {
        let session_path = transcript
            .strip_prefix(local_projects_dir)
            .ok()
            .and_then(path_inside_project);
        let Some(committed_paths) = session_path.and_then(|path| self.by_session_path.get(&path))
        else {
            return false;
        };
        let Some(local_entries) = std::fs::read(transcript)
            .ok()
            .and_then(|bytes| entry_keys(&bytes))
        else {
            return false;
        };

        committed_paths.iter().any(|committed_path| {
            let revision = format!("HEAD:./{committed_path}");
            let committed = git_output(&self.projects_dir, &["cat-file", "--filters", &revision]);
            let Ok(committed) = committed else {
                return false;
            };
            let committed_entries = readable_entry_keys(&committed);
            local_entries.is_subset(&committed_entries)
        })
    }
}

pub fn plan(
    claude_projects_dir: &Path,
    repo_projects_dir: &Path,
    retention_days: u32,
) -> Result<PurgePlan> {
    let mut plan = PurgePlan {
        retention_days,
        ..Default::default()
    };
    let Some(cutoff) =
        OffsetDateTime::now_utc().checked_sub(Duration::days(i64::from(retention_days)))
    else {
        return Ok(plan);
    };
    plan.cutoff = Some(cutoff);

    let mut by_session: std::collections::BTreeMap<String, SessionCopies> =
        std::collections::BTreeMap::new();

    let cache = SummaryCache::load();
    for transcripts_root in [claude_projects_dir, repo_projects_dir] {
        let is_local = transcripts_root == claude_projects_dir;
        let transcripts = transcripts(transcripts_root);
        let progress = crate::progress::bar(transcripts.len(), "Checking transcript ages");
        let summarized: Vec<(PathBuf, Result<crate::parser::ConversationSession>)> = transcripts
            .into_par_iter()
            .progress_with(progress)
            .map(|transcript| {
                let summary = cache.summarize(&transcript).map(|cached| cached.session);
                (transcript, summary)
            })
            .collect();

        for (transcript, summary) in summarized {
            let session = match summary {
                Ok(session) => session,
                Err(error) => {
                    log::warn!("Skipping unreadable {}: {error}", transcript.display());
                    plan.unreadable += 1;
                    if let Some(stem) = transcript.file_stem().and_then(|s| s.to_str()) {
                        by_session.entry(stem.to_string()).or_default().undatable = true;
                    }
                    continue;
                }
            };

            let paths: Vec<PathBuf> = std::iter::once(transcript.clone())
                .chain(sidecars(&transcript))
                .collect();
            let bytes: u64 = paths.iter().map(|path| path_size(path)).sum();
            let last_activity = last_activity(&session);

            let copies = by_session.entry(session.session_id.clone()).or_default();
            if is_local {
                copies
                    .local_transcripts
                    .extend(paths.iter().flat_map(|path| jsonl_files(path)));
            }
            copies.paths.extend(paths);
            copies.bytes += bytes;
            copies.undatable |= last_activity.is_none();
            copies.last_activity = copies.last_activity.max(last_activity);
        }
    }

    let mut aged_out = Vec::new();
    for (session_id, copies) in by_session {
        if copies.undatable {
            plan.undated += 1;
            continue;
        }
        let Some(last_activity) = copies.last_activity else {
            continue;
        };
        if last_activity > cutoff {
            continue;
        }
        aged_out.push((session_id, last_activity, copies));
    }

    let has_local_copies = aged_out
        .iter()
        .any(|(_, _, copies)| !copies.local_transcripts.is_empty());
    let committed = if has_local_copies {
        CommittedTranscripts::read(repo_projects_dir)
    } else {
        CommittedTranscripts::default()
    };
    let progress = crate::progress::bar(aged_out.len(), "Checking the sync repository holds them");
    let backed_up: Vec<bool> = aged_out
        .par_iter()
        .progress_with(progress)
        .map(|(_, _, copies)| committed.holds_all(claude_projects_dir, &copies.local_transcripts))
        .collect();

    let now = OffsetDateTime::now_utc();
    for ((session_id, last_activity, copies), is_backed_up) in aged_out.into_iter().zip(backed_up) {
        if !is_backed_up {
            plan.unsynced += 1;
            continue;
        }
        plan.targets.push(PurgeTarget {
            session_id,
            last_activity,
            age_days: (now - last_activity).whole_days(),
            paths: copies.paths,
            bytes: copies.bytes,
        });
    }

    plan.targets.sort_by_key(|target| target.last_activity);
    Ok(plan)
}

pub fn apply(plan: &PurgePlan) -> Result<PurgeReport> {
    let mut report = PurgeReport::default();

    for target in &plan.targets {
        report.sessions += 1;
        for path in &target.paths {
            let bytes = path_size(path);
            let removed = if path.is_dir() {
                std::fs::remove_dir_all(path)
            } else if path.is_file() {
                std::fs::remove_file(path)
            } else {
                continue;
            };
            match removed {
                Ok(()) => {
                    report.files += 1;
                    report.bytes += bytes;
                }
                Err(error) => report.failures.push(format!("{}: {error}", path.display())),
            }
        }
    }

    Ok(report)
}

pub fn open_sync_repo(repo_root: &Path) -> Result<GitRepo> {
    let repo = GitRepo::open(repo_root)
        .with_context(|| format!("Failed to open repository at {}", repo_root.display()))?;
    repo.has_changes()
        .with_context(|| format!("Cannot read the repository at {}", repo_root.display()))?;
    Ok(repo)
}

pub fn ensure_nothing_uncommitted(repo: &GitRepo) -> Result<()> {
    if repo.has_changes()? {
        bail!(
            "the sync repository has uncommitted changes; run `claude-code-sync push` \
             first, so a purge cannot delete a copy that was never committed"
        );
    }
    Ok(())
}

pub fn commit_removals(repo: &GitRepo, plan: &PurgePlan) -> Result<bool> {
    repo.stage_all()?;
    if !repo.has_changes()? {
        return Ok(false);
    }
    repo.commit(&format!(
        "Purge {} transcripts older than {} days",
        plan.targets.len(),
        plan.retention_days
    ))?;
    Ok(true)
}

fn transcripts(projects_dir: &Path) -> Vec<PathBuf> {
    if !projects_dir.is_dir() {
        return Vec::new();
    }
    walkdir::WalkDir::new(projects_dir)
        .follow_links(false)
        .min_depth(2)
        .max_depth(2)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.path().to_path_buf())
        .filter(|path| path.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect()
}

fn sidecars(transcript: &Path) -> Vec<PathBuf> {
    let Some(directory) = transcript.parent() else {
        return Vec::new();
    };
    let Some(stem) = transcript.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };

    let mut found = Vec::new();
    let session_directory = directory.join(stem);
    if session_directory.is_dir() {
        found.push(session_directory);
    }

    let companion = format!("{stem}.");
    let transcript_name = transcript.file_name();
    let Ok(entries) = std::fs::read_dir(directory) else {
        return found;
    };
    for entry in entries.filter_map(|entry| entry.ok()) {
        if Some(entry.file_name().as_os_str()) == transcript_name {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with(&companion) {
            found.push(entry.path());
        }
    }
    found
}

fn jsonl_files(path: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.file_type().is_file())
        .map(|entry| entry.into_path())
        .filter(|file| file.extension().and_then(|e| e.to_str()) == Some("jsonl"))
        .collect()
}

fn path_inside_project(path: &Path) -> Option<PathBuf> {
    let inside_project: PathBuf = path.components().skip(1).collect();
    let is_inside_project = !inside_project.as_os_str().is_empty();
    is_inside_project.then_some(inside_project)
}

fn entry_key(line: &str) -> Option<EntryKey> {
    let entry: Value = serde_json::from_str(line).ok()?;
    let key = match entry.get("uuid").and_then(Value::as_str) {
        Some(uuid) => EntryKey::Uuid(uuid.to_string()),
        None => EntryKey::Content(entry.to_string()),
    };
    Some(key)
}

fn entry_keys(transcript: &[u8]) -> Option<HashSet<EntryKey>> {
    String::from_utf8_lossy(transcript)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(entry_key)
        .collect()
}

fn readable_entry_keys(transcript: &[u8]) -> HashSet<EntryKey> {
    String::from_utf8_lossy(transcript)
        .lines()
        .filter_map(entry_key)
        .collect()
}

fn git_output(directory: &Path, arguments: &[&str]) -> Result<Vec<u8>> {
    let output = Command::new("git")
        .args(arguments)
        .current_dir(directory)
        .output()
        .with_context(|| format!("Failed to run git in {}", directory.display()))?;
    let succeeded = output.status.success();
    if !succeeded {
        bail!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

fn last_activity(session: &crate::parser::ConversationSession) -> Option<OffsetDateTime> {
    let stamp = session.latest_timestamp()?;
    crate::datetime::parse_rfc3339(stamp)
}

fn path_size(path: &Path) -> u64 {
    if path.is_dir() {
        return walkdir::WalkDir::new(path)
            .follow_links(false)
            .into_iter()
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| entry.metadata().ok())
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len())
            .sum();
    }
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn claude_dir_with(settings: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        if let Some(settings) = settings {
            std::fs::write(dir.path().join("settings.json"), settings).unwrap();
        }
        dir
    }

    #[test]
    fn the_default_window_is_six_months() {
        let claude = claude_dir_with(None);
        assert_eq!(retention_days(claude.path(), None), DEFAULT_RETENTION_DAYS);
    }

    #[test]
    fn a_longer_claude_code_window_wins_over_six_months() {
        let claude = claude_dir_with(Some(r#"{"cleanupPeriodDays": 400}"#));
        assert_eq!(retention_days(claude.path(), None), 400);
    }

    #[test]
    fn a_shorter_claude_code_window_does_not_shorten_ours() {
        let claude = claude_dir_with(Some(r#"{"cleanupPeriodDays": 7}"#));
        assert_eq!(retention_days(claude.path(), None), DEFAULT_RETENTION_DAYS);
    }

    #[test]
    fn unreadable_settings_fall_back_to_claude_codes_default() {
        let claude = claude_dir_with(Some("{ not json"));
        assert_eq!(retention_days(claude.path(), None), DEFAULT_RETENTION_DAYS);
        assert_eq!(
            claude_code_retention_days(claude.path()),
            CLAUDE_CODE_DEFAULT_RETENTION_DAYS
        );
    }

    #[test]
    fn the_longest_user_level_window_wins() {
        let claude = claude_dir_with(Some(r#"{"cleanupPeriodDays": 200}"#));
        std::fs::write(
            claude.path().join("settings.local.json"),
            r#"{"cleanupPeriodDays": 400}"#,
        )
        .unwrap();
        assert_eq!(retention_days(claude.path(), None), 400);

        std::fs::write(
            claude.path().join("settings.local.json"),
            r#"{"cleanupPeriodDays": 10}"#,
        )
        .unwrap();
        assert_eq!(
            retention_days(claude.path(), None),
            200,
            "a shorter override never shortens the purge window"
        );
    }

    #[test]
    fn an_absurd_window_leaves_nothing_to_purge_instead_of_panicking() {
        let claude = tempfile::tempdir().unwrap();
        let repo = tempfile::tempdir().unwrap();
        let days = retention_days(claude.path(), Some(u32::MAX));

        let plan = plan(claude.path(), repo.path(), days).unwrap();

        assert!(plan.is_empty());
        assert!(plan.cutoff.is_none());
    }

    #[test]
    fn a_configured_window_wins_down_to_the_minimum() {
        let claude = claude_dir_with(Some(r#"{"cleanupPeriodDays": 400}"#));
        assert_eq!(retention_days(claude.path(), Some(500)), 500);
        assert_eq!(retention_days(claude.path(), Some(180)), 180);
        assert_eq!(
            retention_days(claude.path(), Some(1)),
            MINIMUM_RETENTION_DAYS
        );
    }
}
