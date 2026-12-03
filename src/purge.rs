use anyhow::{bail, Context, Result};
use indicatif::ParallelProgressIterator;
use rayon::prelude::*;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::thread::JoinHandle;
use std::time::SystemTime;
use time::{Duration, OffsetDateTime};

use crate::git::GitRepo;
use crate::live_file::{self, SetAside};
use crate::sync::summary_cache::SummaryCache;

pub const MINIMUM_RETENTION_DAYS: u32 = 30;

pub const DEFAULT_RETENTION_DAYS: u32 = 180;

pub const CLAUDE_CODE_DEFAULT_RETENTION_DAYS: u32 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedFile {
    pub path: PathBuf,
    pub bytes: u64,
    pub modified: Option<SystemTime>,
}

impl PlannedFile {
    fn stat(path: PathBuf) -> Self {
        let metadata = std::fs::symlink_metadata(&path).ok();
        PlannedFile {
            bytes: metadata.as_ref().map_or(0, std::fs::Metadata::len),
            modified: metadata.and_then(|metadata| metadata.modified().ok()),
            path,
        }
    }

    fn is_same_version_as(&self, other: &PlannedFile) -> bool {
        self.bytes == other.bytes && self.modified == other.modified
    }
}

#[derive(Debug, Clone)]
pub struct PurgeTarget {
    pub session_id: String,
    pub last_activity: OffsetDateTime,
    pub age_days: i64,
    pub transcripts: Vec<PathBuf>,
    pub files: Vec<PlannedFile>,
    pub bytes: u64,
}

#[derive(Debug, Default)]
pub struct PurgePlan {
    pub claude_projects_dir: PathBuf,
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
    pub changed: Vec<String>,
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

const COMMITTED_BYTES_PER_CHUNK: usize = 256 * 1024 * 1024;

#[derive(Default)]
struct SessionCopies {
    last_activity: Option<OffsetDateTime>,
    undatable: bool,
    transcripts: Vec<PathBuf>,
    files: Vec<PlannedFile>,
    local_files: Vec<PathBuf>,
}

#[derive(Debug, PartialEq, Eq, Hash)]
enum EntryKey {
    Uuid(String),
    Content(String),
}

struct CommittedFile {
    path: String,
    object_id: String,
}

type Comparison<'a> = (&'a CommittedFile, Vec<&'a Path>);

#[derive(Default)]
struct CommittedFiles {
    projects_dir: PathBuf,
    repo_prefix: String,
    by_session_path: HashMap<PathBuf, Vec<CommittedFile>>,
    changed_in_worktree: HashSet<String>,
}

impl CommittedFiles {
    fn read(projects_dir: &Path) -> Self {
        Self::try_read(projects_dir).unwrap_or_else(|error| {
            log::debug!(
                "No committed files under {}: {error:#}",
                projects_dir.display()
            );
            Self::default()
        })
    }

    fn try_read(projects_dir: &Path) -> Result<Self> {
        let prefix = git_output(projects_dir, &["rev-parse", "--show-prefix"])?;
        let repo_prefix = String::from_utf8_lossy(&prefix).trim_end().to_string();
        let listing = git_output(projects_dir, &["ls-tree", "-r", "-z", "HEAD"])?;
        let changes = git_output(
            projects_dir,
            &[
                "diff",
                "--no-renames",
                "--name-only",
                "-z",
                "--relative",
                "HEAD",
                "--",
                ".",
            ],
        )?;

        let mut by_session_path: HashMap<PathBuf, Vec<CommittedFile>> = HashMap::new();
        for record in String::from_utf8_lossy(&listing).split('\0') {
            let Some(committed_file) = committed_blob(record) else {
                continue;
            };
            let Some(session_path) = path_inside_project(Path::new(&committed_file.path)) else {
                continue;
            };
            by_session_path
                .entry(session_path)
                .or_default()
                .push(committed_file);
        }
        let changed_in_worktree = String::from_utf8_lossy(&changes)
            .split('\0')
            .filter(|path| !path.is_empty())
            .map(str::to_string)
            .collect();

        Ok(Self {
            projects_dir: projects_dir.to_path_buf(),
            repo_prefix,
            by_session_path,
            changed_in_worktree,
        })
    }

    fn held_local_files(
        &self,
        local_projects_dir: &Path,
        local_files: &[&PathBuf],
    ) -> HashSet<PathBuf> {
        let mut comparisons: HashMap<&str, Comparison> = HashMap::new();
        for local_file in local_files {
            for committed_file in self.candidates(local_projects_dir, local_file) {
                comparisons
                    .entry(committed_file.path.as_str())
                    .or_insert_with(|| (committed_file, Vec::new()))
                    .1
                    .push(local_file.as_path());
            }
        }
        let (in_worktree, in_history): (Vec<Comparison>, Vec<Comparison>) = comparisons
            .into_values()
            .partition(|(committed_file, _)| self.is_unchanged_in_worktree(committed_file));

        let progress = crate::progress::bar(
            in_worktree.len() + in_history.len(),
            "Checking the sync repository holds them",
        );
        let mut held: HashSet<PathBuf> = in_worktree
            .par_iter()
            .inspect(|_| progress.inc(1))
            .flat_map_iter(|(committed_file, local_files)| {
                let content = std::fs::read(self.projects_dir.join(&committed_file.path));
                content
                    .map(|content| held_by(&content, local_files))
                    .unwrap_or_default()
            })
            .collect();
        held.extend(self.held_by_history(&in_history, &progress));
        held
    }

    fn candidates(&self, local_projects_dir: &Path, local_file: &Path) -> &[CommittedFile] {
        local_file
            .strip_prefix(local_projects_dir)
            .ok()
            .and_then(path_inside_project)
            .and_then(|session_path| self.by_session_path.get(&session_path))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    fn is_unchanged_in_worktree(&self, committed_file: &CommittedFile) -> bool {
        if self.changed_in_worktree.contains(&committed_file.path) {
            return false;
        }
        std::fs::symlink_metadata(self.projects_dir.join(&committed_file.path))
            .is_ok_and(|metadata| metadata.is_file())
    }

    fn held_by_history(
        &self,
        comparisons: &[Comparison],
        progress: &indicatif::ProgressBar,
    ) -> Vec<PathBuf> {
        let readable: Vec<&Comparison> = comparisons
            .iter()
            .filter(|(committed_file, _)| !committed_file.path.contains('\n'))
            .collect();
        if readable.is_empty() {
            return Vec::new();
        }
        self.fetch_missing(&readable);
        self.read_history(&readable, progress)
            .unwrap_or_else(|error| {
                log::warn!("Could not read the sync repository's last commit: {error:#}");
                Vec::new()
            })
    }

    fn fetch_missing(&self, comparisons: &[&Comparison]) {
        let object_ids: String = comparisons
            .iter()
            .map(|(committed_file, _)| format!("{}\n", committed_file.object_id))
            .collect();
        let listing = git_with_input(
            &self.projects_dir,
            &["cat-file", "--batch-check=%(objectname)"],
            object_ids.into_bytes(),
        );
        let listing = match listing {
            Ok(listing) => listing,
            Err(error) => {
                log::debug!("Could not list missing committed files: {error:#}");
                return;
            }
        };
        let missing: String = String::from_utf8_lossy(&listing)
            .lines()
            .filter_map(|line| line.strip_suffix(" missing"))
            .map(|object_id| format!("{object_id}\n"))
            .collect();
        if missing.is_empty() {
            return;
        }

        let remote = git_output(&self.projects_dir, &["config", "extensions.partialClone"])
            .map(|name| String::from_utf8_lossy(&name).trim().to_string())
            .unwrap_or_else(|_| "origin".to_string());
        let fetched = git_with_input(
            &self.projects_dir,
            &[
                "-c",
                "fetch.negotiationAlgorithm=noop",
                "fetch",
                &remote,
                "--no-tags",
                "--no-write-fetch-head",
                "--recurse-submodules=no",
                "--filter=blob:none",
                "--stdin",
            ],
            missing.into_bytes(),
        );
        if let Err(error) = fetched {
            log::warn!("Could not download the sync repository's committed files: {error:#}");
        }
    }

    fn read_history(
        &self,
        comparisons: &[&Comparison],
        progress: &indicatif::ProgressBar,
    ) -> Result<Vec<PathBuf>> {
        let requests: String = comparisons
            .iter()
            .map(|(committed_file, _)| {
                format!(
                    "{} {}{}\n",
                    committed_file.object_id, self.repo_prefix, committed_file.path
                )
            })
            .collect();
        let (mut batch, writer) = spawn_git(
            &self.projects_dir,
            &["cat-file", "--batch", "--filters"],
            requests.into_bytes(),
            Stdio::null(),
        )?;
        let stdout = batch.stdout.take().context("git cat-file has no output")?;
        let mut output = BufReader::new(stdout);

        let mut held = Vec::new();
        let mut pending = comparisons;
        while !pending.is_empty() {
            let contents = read_batch_chunk(&mut output, pending.len())?;
            let (chunk, rest) = pending.split_at(contents.len());
            pending = rest;
            let chunk_held: Vec<PathBuf> = chunk
                .par_iter()
                .zip(contents)
                .flat_map_iter(|((_, local_files), content)| {
                    content
                        .map(|content| held_by(&content, local_files))
                        .unwrap_or_default()
                })
                .collect();
            held.extend(chunk_held);
            progress.inc(chunk.len() as u64);
        }

        batch.wait()?;
        finish_writing(writer)?;
        Ok(held)
    }
}

fn committed_blob(record: &str) -> Option<CommittedFile> {
    let (header, path) = record.split_once('\t')?;
    let mut fields = header.split(' ');
    let _mode = fields.next()?;
    let is_blob = fields.next()? == "blob";
    let object_id = fields.next()?;
    is_blob.then(|| CommittedFile {
        path: path.to_string(),
        object_id: object_id.to_string(),
    })
}

fn held_by(committed: &[u8], local_files: &[&Path]) -> Vec<PathBuf> {
    local_files
        .iter()
        .filter(|local_file| holds(committed, local_file))
        .map(|local_file| local_file.to_path_buf())
        .collect()
}

fn holds(committed: &[u8], local_file: &Path) -> bool {
    let Ok(local) = std::fs::read(local_file) else {
        return false;
    };
    holds_content(committed, &local, is_transcript(local_file))
}

fn is_transcript(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()) == Some("jsonl")
}

fn holds_content(committed: &[u8], local: &[u8], is_transcript: bool) -> bool {
    if !is_transcript {
        return local == committed;
    }
    let Some(local_entries) = entry_keys(local) else {
        return false;
    };
    local_entries.is_subset(&readable_entry_keys(committed))
}

fn read_batch_chunk(output: &mut impl BufRead, most: usize) -> Result<Vec<Option<Vec<u8>>>> {
    let mut contents = Vec::new();
    let mut chunk_bytes = 0;
    while contents.len() < most && chunk_bytes < COMMITTED_BYTES_PER_CHUNK {
        let content = read_batch_object(output)?;
        chunk_bytes += content.as_ref().map_or(0, Vec::len);
        contents.push(content);
    }
    Ok(contents)
}

fn read_batch_object(output: &mut impl BufRead) -> Result<Option<Vec<u8>>> {
    let mut header = String::new();
    let header_bytes = output.read_line(&mut header)?;
    if header_bytes == 0 {
        bail!("git cat-file stopped before printing every committed file");
    }
    let fields: Vec<&str> = header.trim_end().split(' ').collect();
    let [_, _, size] = fields[..] else {
        return Ok(None);
    };
    let size: usize = size.parse()?;
    let mut content = vec![0; size + 1];
    output.read_exact(&mut content)?;
    content.pop();
    Ok(Some(content))
}

pub fn plan(
    claude_projects_dir: &Path,
    repo_projects_dir: &Path,
    retention_days: u32,
) -> Result<PurgePlan> {
    let mut plan = PurgePlan {
        claude_projects_dir: claude_projects_dir.to_path_buf(),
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
        let summarized: Vec<SummarizedTranscript> = transcripts
            .into_par_iter()
            .progress_with(progress)
            .map(|transcript| {
                let files = session_files(std::slice::from_ref(&transcript));
                let summary = cache.summarize(&transcript).map(|cached| cached.session);
                (transcript, files, summary)
            })
            .collect();

        for (transcript, files, summary) in summarized {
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

            let last_activity = last_activity(&session);

            let copies = by_session.entry(session.session_id.clone()).or_default();
            if is_local {
                copies
                    .local_files
                    .extend(files.iter().map(|file| file.path.clone()));
            }
            copies.transcripts.push(transcript);
            copies.files.extend(files);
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

    let local_files: Vec<&PathBuf> = aged_out
        .iter()
        .flat_map(|(_, _, copies)| &copies.local_files)
        .collect();
    let held = if local_files.is_empty() {
        HashSet::new()
    } else {
        CommittedFiles::read(repo_projects_dir).held_local_files(claude_projects_dir, &local_files)
    };

    let now = OffsetDateTime::now_utc();
    for (session_id, last_activity, copies) in aged_out {
        let is_backed_up = copies.local_files.iter().all(|file| held.contains(file));
        if !is_backed_up {
            plan.unsynced += 1;
            continue;
        }
        let mut files = copies.files;
        sort_files(&mut files);
        plan.targets.push(PurgeTarget {
            session_id,
            last_activity,
            age_days: (now - last_activity).whole_days(),
            transcripts: copies.transcripts,
            bytes: files.iter().map(|file| file.bytes).sum(),
            files,
        });
    }

    plan.targets.sort_by_key(|target| target.last_activity);
    Ok(plan)
}

pub fn apply(plan: &PurgePlan) -> Result<PurgeReport> {
    apply_with(plan, |_| {})
}

#[doc(hidden)]
pub fn apply_with(plan: &PurgePlan, mut before_removing: impl FnMut(&Path)) -> Result<PurgeReport> {
    let mut report = PurgeReport::default();
    let mut sessions = Vec::new();

    for target in &plan.targets {
        let current_files = session_files(&target.transcripts);
        if current_files != target.files {
            report.changed.push(target.session_id.clone());
            continue;
        }

        let (local_files, repo_files): (Vec<&PlannedFile>, Vec<&PlannedFile>) = target
            .files
            .iter()
            .partition(|file| file.path.starts_with(&plan.claude_projects_dir));
        let set_aside = set_session_aside(&local_files, &mut before_removing);
        match set_aside {
            Ok(moved) => sessions.push(SessionSetAside {
                target,
                moved,
                repo_files,
            }),
            Err((moved, failure)) => {
                put_session_back(moved, &mut report);
                report.failures.push(failure);
            }
        }
    }

    let is_whole = find_sessions_left_whole(&sessions);
    for (session, is_whole) in sessions.into_iter().zip(is_whole) {
        if !is_whole {
            put_session_back(session.moved, &mut report);
            report.changed.push(session.target.session_id.clone());
            continue;
        }
        for (file, set_aside) in session.moved {
            delete(file, &set_aside.moved_to, &mut report);
        }
        for file in session.repo_files {
            before_removing(&file.path);
            delete(file, &file.path, &mut report);
        }
        report.sessions += 1;
        remove_empty_session_directories(&session.target.transcripts);
    }

    Ok(report)
}

struct SessionSetAside<'a> {
    target: &'a PurgeTarget,
    moved: MovedAside<'a>,
    repo_files: Vec<&'a PlannedFile>,
}

type MovedAside<'a> = Vec<(&'a PlannedFile, SetAside)>;

fn set_session_aside<'a>(
    local_files: &[&'a PlannedFile],
    before_removing: &mut impl FnMut(&Path),
) -> std::result::Result<MovedAside<'a>, (MovedAside<'a>, String)> {
    let mut moved = Vec::new();
    for &file in local_files {
        before_removing(&file.path);
        let moved_aside = live_file::set_aside(&file.path);
        match moved_aside {
            Ok(set_aside) => moved.push((file, set_aside)),
            Err(error) => return Err((moved, format!("{error:#}"))),
        }
    }
    Ok(moved)
}

fn find_sessions_left_whole(sessions: &[SessionSetAside]) -> Vec<bool> {
    let all_moved: Vec<&(&PlannedFile, SetAside)> =
        sessions.iter().flat_map(|session| &session.moved).collect();
    let set_asides: Vec<&SetAside> = all_moved.iter().map(|(_, set_aside)| set_aside).collect();
    let unchanged = live_file::find_unchanged_and_left_alone(&set_asides, |index, set_aside| {
        let moved_version = PlannedFile::stat(set_aside.moved_to.clone());
        all_moved[index].0.is_same_version_as(&moved_version)
    });

    let mut unchanged = unchanged.into_iter();
    sessions
        .iter()
        .map(|session| {
            let session_unchanged: Vec<bool> =
                unchanged.by_ref().take(session.moved.len()).collect();
            session_unchanged.iter().all(|is_unchanged| *is_unchanged)
        })
        .collect()
}

fn delete(file: &PlannedFile, path: &Path, report: &mut PurgeReport) {
    match std::fs::remove_file(path) {
        Ok(()) => {
            report.files += 1;
            report.bytes += file.bytes;
        }
        Err(error) => report
            .failures
            .push(format!("Failed to delete {}: {error}", path.display())),
    }
}

fn put_session_back(moved: MovedAside, report: &mut PurgeReport) {
    for (_, set_aside) in moved {
        let put_back = set_aside.put_back();
        if let Err(error) = put_back {
            report.failures.push(format!("{error:#}"));
        }
    }
}

type SummarizedTranscript = (
    PathBuf,
    Vec<PlannedFile>,
    Result<crate::parser::ConversationSession>,
);

fn session_files(transcripts: &[PathBuf]) -> Vec<PlannedFile> {
    let mut files: Vec<PlannedFile> = transcripts
        .iter()
        .flat_map(|transcript| std::iter::once(transcript.clone()).chain(sidecars(transcript)))
        .flat_map(|path| files_within(&path))
        .map(PlannedFile::stat)
        .collect();
    sort_files(&mut files);
    files
}

fn sort_files(files: &mut Vec<PlannedFile>) {
    files.sort_by(|left, right| left.path.cmp(&right.path));
    files.dedup();
}

fn remove_empty_session_directories(transcripts: &[PathBuf]) {
    let directories = transcripts
        .iter()
        .flat_map(|transcript| sidecars(transcript))
        .flat_map(|sidecar| {
            walkdir::WalkDir::new(sidecar)
                .follow_links(false)
                .contents_first(true)
                .into_iter()
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_type().is_dir())
                .map(walkdir::DirEntry::into_path)
                .collect::<Vec<_>>()
        });
    for directory in directories {
        if let Err(error) = std::fs::remove_dir(&directory) {
            log::debug!("Kept {}: {error}", directory.display());
        }
    }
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

pub fn commit_removals(repo: &GitRepo, plan: &PurgePlan, report: &PurgeReport) -> Result<bool> {
    repo.stage_all()?;
    if !repo.has_changes()? {
        return Ok(false);
    }
    repo.commit(&format!(
        "Purge {} transcripts older than {} days",
        report.sessions, plan.retention_days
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

fn files_within(path: &Path) -> Vec<PathBuf> {
    walkdir::WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| match entry {
            Ok(entry) if entry.file_type().is_dir() => None,
            Ok(entry) => Some(entry.into_path()),
            Err(error) => Some(error.path().unwrap_or(path).to_path_buf()),
        })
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
    git_with_input(directory, arguments, Vec::new())
}

fn spawn_git(
    directory: &Path,
    arguments: &[&str],
    input: Vec<u8>,
    stderr: Stdio,
) -> Result<(Child, JoinHandle<std::io::Result<()>>)> {
    let mut child = crate::git::build_git_command()
        .args(arguments)
        .current_dir(directory)
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .spawn()
        .with_context(|| format!("Failed to run git in {}", directory.display()))?;
    let mut stdin = child.stdin.take().context("git has no input")?;
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    Ok((child, writer))
}

fn git_with_input(directory: &Path, arguments: &[&str], input: Vec<u8>) -> Result<Vec<u8>> {
    let (child, writer) = spawn_git(directory, arguments, input, Stdio::piped())?;
    let output = child
        .wait_with_output()
        .with_context(|| format!("Failed to run git in {}", directory.display()))?;
    let succeeded = output.status.success();
    if !succeeded {
        bail!(
            "git {} failed: {}",
            arguments.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    finish_writing(writer)?;
    Ok(output.stdout)
}

fn finish_writing(writer: JoinHandle<std::io::Result<()>>) -> Result<()> {
    let written = writer
        .join()
        .map_err(|_| anyhow::anyhow!("the git input writer panicked"))?;
    written.context("Failed to send input to git")
}

fn last_activity(session: &crate::parser::ConversationSession) -> Option<OffsetDateTime> {
    let stamp = session.latest_timestamp()?;
    crate::datetime::parse_rfc3339(stamp)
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
