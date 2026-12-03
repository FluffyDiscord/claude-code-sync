use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

use crate::filter::FilterConfig;

use super::denylist::{is_denied, is_unsafe_rel_path};
use super::memory_index::{
    count_new_entries, drop_entries_without_file, is_memory_index, merge_memory_index_3way,
    MEMORY_INDEX_FILE,
};
use super::registry::{
    CategoryDescriptor, CategoryId, DestRoot, MergeStrategy, SourceSpec, ARTIFACTS_SUBDIR, REGISTRY,
};
use super::tokens::PathTokens;
use super::tracked::{self, SyncedHashes, SyncedIndexes, TrackedPaths};
use super::union_jsonl::merge_history_lines;
use crate::later_timestamps::keep_later_timestamps;
use crate::live_file;

pub fn is_category_enabled(desc: &CategoryDescriptor, filter: &FilterConfig) -> bool {
    match desc.id {
        CategoryId::ProjectAttachments => !filter.exclude_attachments,
        _ => filter.sync_artifacts.is_enabled(desc.id),
    }
}

fn active_categories(
    filter: &FilterConfig,
) -> impl Iterator<Item = &'static CategoryDescriptor> + '_ {
    REGISTRY.iter().filter(|d| is_category_enabled(d, filter))
}

fn owning_category(
    key: &str,
    repo_root: &Path,
    filter: &FilterConfig,
) -> Option<&'static CategoryDescriptor> {
    REGISTRY
        .iter()
        .filter_map(|desc| {
            let category_root = category_repo_root(desc, repo_root, filter);
            let prefix = repo_relative(repo_root, &category_root)?;
            let owns_key = Path::new(key).starts_with(&prefix);
            owns_key.then_some((prefix.len(), desc))
        })
        .max_by_key(|(prefix_length, _)| *prefix_length)
        .map(|(_, desc)| desc)
}

fn belongs_to_inactive_category(key: &str, repo_root: &Path, filter: &FilterConfig) -> bool {
    owning_category(key, repo_root, filter).is_some_and(|desc| !is_category_enabled(desc, filter))
}

fn kept_for_inactive_categories(
    entries: &std::collections::BTreeMap<String, String>,
    repo_root: &Path,
    filter: &FilterConfig,
) -> std::collections::BTreeMap<String, String> {
    entries
        .iter()
        .filter(|(key, _)| belongs_to_inactive_category(key, repo_root, filter))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn tracked_for_inactive_categories(
    tracked: &TrackedPaths,
    repo_root: &Path,
    filter: &FilterConfig,
) -> Vec<String> {
    tracked
        .iter()
        .filter(|key| belongs_to_inactive_category(key, repo_root, filter))
        .cloned()
        .collect()
}

fn is_union_index(desc: &CategoryDescriptor, rel: &Path) -> bool {
    desc.merge == MergeStrategy::UnionMemoryIndex && is_memory_index(rel)
}

fn index_base<'a>(
    indexes: &'a SyncedIndexes,
    repo_root: &Path,
    repo_path: &Path,
) -> Option<&'a [u8]> {
    let key = repo_relative(repo_root, repo_path)?;
    indexes.get(&key).map(String::as_bytes)
}

fn category_repo_root(
    desc: &CategoryDescriptor,
    repo_root: &Path,
    filter: &FilterConfig,
) -> PathBuf {
    match desc.dest {
        DestRoot::Artifacts => repo_root.join(ARTIFACTS_SUBDIR).join(desc.repo_subdir),
        DestRoot::SessionTree => repo_root.join(&filter.sync_subdirectory),
    }
}

fn extension_excluded(desc: &CategoryDescriptor, path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(|ext| {
            desc.exclude_extensions
                .iter()
                .any(|x| ext.eq_ignore_ascii_case(x))
        })
        .unwrap_or(false)
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct CategoryCounts {
    pub category: CategoryId,
    #[serde(default)]
    pub added: usize,
    #[serde(default)]
    pub modified: usize,
    #[serde(default)]
    pub unchanged: usize,
    #[serde(default)]
    pub skipped: usize,
    #[serde(default)]
    pub merged_entries: usize,
    #[serde(default)]
    pub deleted: usize,
}

impl CategoryCounts {
    fn new(category: CategoryId) -> Self {
        CategoryCounts {
            category,
            added: 0,
            modified: 0,
            unchanged: 0,
            skipped: 0,
            merged_entries: 0,
            deleted: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtifactChangeKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactChange {
    pub category: CategoryId,
    pub kind: ArtifactChangeKind,
    pub path: PathBuf,
}

#[derive(Debug, Clone, Default)]
pub struct ArtifactReport {
    pub counts: Vec<CategoryCounts>,
    pub changes: Vec<ArtifactChange>,
}

impl ArtifactReport {
    pub fn total_added(&self) -> usize {
        self.counts.iter().map(|c| c.added).sum()
    }
    pub fn total_modified(&self) -> usize {
        self.counts.iter().map(|c| c.modified).sum()
    }
    pub fn total_unchanged(&self) -> usize {
        self.counts.iter().map(|c| c.unchanged).sum()
    }
    pub fn total_deleted(&self) -> usize {
        self.counts.iter().map(|c| c.deleted).sum()
    }

    fn record(&mut self, category: CategoryId, kind: ArtifactChangeKind, path: &Path) {
        self.changes.push(ArtifactChange {
            category,
            kind,
            path: path.to_path_buf(),
        });
    }
}

struct CollectedFile {
    abs: PathBuf,
    rel: PathBuf,
}

fn walk_honoring_gitignores_inside(base: &Path) -> ignore::Walk {
    ignore::WalkBuilder::new(base)
        .standard_filters(false)
        .git_ignore(true)
        .require_git(false)
        .follow_links(false)
        .build()
}

fn collect(
    desc: &CategoryDescriptor,
    claude_dir: &Path,
    filter: &FilterConfig,
    skipped: &mut usize,
    held_back: &mut Vec<PathBuf>,
) -> Result<Vec<CollectedFile>> {
    let max_file_size = filter.max_file_size_bytes;
    let mut files = Vec::new();

    match desc.source {
        SourceSpec::Files(list) => {
            for entry in list {
                let claude_rel = Path::new(entry);
                if is_denied(claude_rel) {
                    *skipped += 1;
                    continue;
                }
                let abs = claude_dir.join(entry);
                if !abs.is_file() {
                    continue;
                }
                let rel = claude_rel
                    .file_name()
                    .map(PathBuf::from)
                    .unwrap_or_else(|| claude_rel.to_path_buf());
                files.push(CollectedFile { abs, rel });
            }
        }
        SourceSpec::Dir(dir) => {
            let base = claude_dir.join(dir);
            if !base.is_dir() {
                return Ok(files);
            }
            let mut project_names: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            for entry in walk_honoring_gitignores_inside(&base).filter_map(|e| e.ok()) {
                let is_file = entry.file_type().is_some_and(|kind| kind.is_file());
                if !is_file {
                    continue;
                }
                let abs = entry.path();
                let claude_rel = abs.strip_prefix(claude_dir).unwrap_or(abs);
                if is_denied(claude_rel) {
                    *skipped += 1;
                    continue;
                }
                if extension_excluded(desc, abs) {
                    continue;
                }
                let mut rel = abs.strip_prefix(&base).unwrap_or(abs).to_path_buf();
                if desc.dest == DestRoot::SessionTree {
                    let mut parts = rel.components();
                    let Some(encoded) = parts.next().and_then(|c| c.as_os_str().to_str()) else {
                        *skipped += 1;
                        continue;
                    };
                    let project_is_synced = crate::project_map::is_synced(filter, encoded);
                    if !project_is_synced {
                        continue;
                    }
                    let project = project_names
                        .entry(encoded.to_string())
                        .or_insert_with(|| {
                            crate::project_map::repo_dir_name_in(filter, &base, encoded)
                        })
                        .clone();
                    rel = Path::new(&project).join(parts.as_path());
                }
                if entry.metadata().map(|m| m.len()).unwrap_or(0) > max_file_size {
                    log::warn!("Skipping {} (exceeds max_file_size_bytes)", abs.display());
                    *skipped += 1;
                    held_back.push(rel);
                    continue;
                }
                files.push(CollectedFile {
                    abs: abs.to_path_buf(),
                    rel,
                });
            }
        }
    }

    Ok(files)
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn stage_beside(
    path: &Path,
    content: &[u8],
    mode_source: &Path,
) -> Result<tempfile::NamedTempFile> {
    let parent = path
        .parent()
        .with_context(|| format!("No parent directory for {}", path.display()))?;
    fs::create_dir_all(parent)?;
    let tmp = tempfile::NamedTempFile::new_in(parent)?;
    fs::write(tmp.path(), content)?;
    #[cfg(unix)]
    {
        if let Some(mode) = get_mode_for_copy(path, mode_source) {
            set_mode(tmp.path(), mode);
        }
    }
    Ok(tmp)
}

fn write_atomic(path: &Path, content: &[u8], mode_source: &Path) -> Result<()> {
    stage_beside(path, content, mode_source)?
        .persist(path)
        .with_context(|| format!("Failed to persist {}", path.display()))?;
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum MergeOutcome {
    Written(usize),
    AlreadyMerged,
    KeptChanging,
    LinkTargetMissing,
}

fn write_merged(
    path: &Path,
    mode_source: &Path,
    merge: impl Fn(&[u8]) -> (Vec<u8>, usize),
) -> Result<MergeOutcome> {
    write_merged_with(path, mode_source, merge, live_file::wait_for_late_writers)
}

fn write_merged_with(
    path: &Path,
    mode_source: &Path,
    merge: impl Fn(&[u8]) -> (Vec<u8>, usize),
    on_step: impl FnMut(live_file::Step),
) -> Result<MergeOutcome> {
    let mut new_entries = 0;
    let merge_held = |held: Option<&[u8]>| {
        let (merged, added) = merge(held.unwrap_or_default());
        new_entries = added;
        Ok(live_file::Edit::Replace(merged))
    };

    let outcome = live_file::rewrite_with(path, merge_held, on_step)?;
    match outcome {
        live_file::Outcome::Written => {
            align_executable_bit(path, mode_source);
            Ok(MergeOutcome::Written(new_entries))
        }
        live_file::Outcome::Kept => Ok(MergeOutcome::AlreadyMerged),
        live_file::Outcome::KeptChanging => Ok(MergeOutcome::KeptChanging),
        live_file::Outcome::LinkTargetMissing => Ok(MergeOutcome::LinkTargetMissing),
    }
}

fn write_planned_with(
    path: &Path,
    content: &[u8],
    planned_hash: &Option<String>,
    mode_source: &Path,
    on_step: impl FnMut(live_file::Step),
) -> Result<bool> {
    let mut changed_after_planning = false;
    let replace_unless_changed = |held: Option<&[u8]>| {
        let held_hash = held.map(tracked::hash_content);
        changed_after_planning = held_hash != *planned_hash;
        if changed_after_planning {
            return Ok(live_file::Edit::Keep);
        }
        Ok(live_file::Edit::Replace(content.to_vec()))
    };

    let outcome = live_file::rewrite_with(path, replace_unless_changed, on_step)?;
    if changed_after_planning {
        warn_kept_after_planning(path);
        return Ok(false);
    }
    if outcome == live_file::Outcome::KeptChanging {
        warn_kept_changing(path);
        return Ok(false);
    }
    if outcome == live_file::Outcome::LinkTargetMissing {
        return Ok(false);
    }
    align_executable_bit(path, mode_source);
    Ok(true)
}

fn write_planned(
    path: &Path,
    content: &[u8],
    planned_hash: &Option<String>,
    mode_source: &Path,
) -> Result<bool> {
    write_planned_with(
        path,
        content,
        planned_hash,
        mode_source,
        live_file::wait_for_late_writers,
    )
}

fn hash_of_file(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(tracked::hash_content(&bytes))
}

fn changed_since_planned(path: &Path, planned_hash: &Option<String>) -> bool {
    let current_hash = hash_of_file(path);
    current_hash != *planned_hash
}

fn warn_kept_changing(path: &Path) {
    log::warn!(
        "{} kept changing, or Claude Code kept it locked, while it was being merged, \
         so it was left as it is; the next pull merges it",
        path.display()
    );
}

fn warn_kept_after_planning(path: &Path) {
    log::warn!(
        "{} changed here after the pull was planned; kept this machine's version",
        path.display()
    );
}

#[cfg(unix)]
fn get_mode_for_copy(destination: &Path, mode_source: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;

    let source_mode = fs::metadata(mode_source).ok()?.permissions().mode();
    let base = match fs::metadata(destination) {
        Ok(existing) => existing.permissions().mode() & 0o777,
        Err(_) => 0o600,
    };
    if source_mode & 0o111 == 0 {
        return Some(base);
    }
    Some(base | 0o100)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> bool {
    use std::os::unix::fs::PermissionsExt;

    if let Err(error) = fs::set_permissions(path, fs::Permissions::from_mode(mode)) {
        log::warn!("Could not set permissions on {}: {error}", path.display());
        return false;
    }
    let applied = fs::metadata(path).map(|m| m.permissions().mode() & 0o777);
    applied.is_ok_and(|applied| applied == mode)
}

#[cfg(unix)]
fn executable_bit_differs(path: &Path, mode_source: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    if is_symlink(path) {
        return false;
    }
    let Some(wanted) = get_mode_for_copy(path, mode_source) else {
        return false;
    };
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    metadata.permissions().mode() & 0o777 != wanted
}

#[cfg(not(unix))]
fn executable_bit_differs(_path: &Path, _mode_source: &Path) -> bool {
    false
}

#[cfg(unix)]
fn is_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink())
}

#[cfg(unix)]
fn align_executable_bit(path: &Path, mode_source: &Path) -> bool {
    if !executable_bit_differs(path, mode_source) {
        return false;
    }
    let Some(mode) = get_mode_for_copy(path, mode_source) else {
        return false;
    };
    set_mode(path, mode)
}

#[cfg(not(unix))]
fn align_executable_bit(_path: &Path, _mode_source: &Path) -> bool {
    false
}

pub fn push_artifacts(
    claude_dir: &Path,
    repo_root: &Path,
    filter: &FilterConfig,
) -> Result<ArtifactReport> {
    compare_or_push_artifacts(claude_dir, repo_root, filter, true)
}

pub fn preview_push_artifacts(
    claude_dir: &Path,
    repo_root: &Path,
    filter: &FilterConfig,
) -> Result<ArtifactReport> {
    compare_or_push_artifacts(claude_dir, repo_root, filter, false)
}

fn compare_or_push_artifacts(
    claude_dir: &Path,
    repo_root: &Path,
    filter: &FilterConfig,
    writes: bool,
) -> Result<ArtifactReport> {
    let write = |dest: &Path, content: &[u8], mode_source: &Path| -> Result<()> {
        if !writes {
            return Ok(());
        }
        write_atomic(dest, content, mode_source)
    };
    let mut report = ArtifactReport::default();
    let tokens = PathTokens::for_claude_dir(claude_dir);
    let tracked_before = load_tracked(claude_dir, repo_root, filter);
    let mut tracked_now = TrackedPaths::new();
    let synced_indexes = tracked::load_synced_indexes(claude_dir, repo_root);
    let synced_hashes = tracked::load_synced_hashes(claude_dir, repo_root);

    for desc in active_categories(filter) {
        let mut counts = CategoryCounts::new(desc.id);

        let mut held_back = Vec::new();
        let mut files = collect(
            desc,
            claude_dir,
            filter,
            &mut counts.skipped,
            &mut held_back,
        )?;
        files.sort_by_key(|file| is_memory_index(&file.rel));
        let category_root = category_repo_root(desc, repo_root, filter);

        if desc.mirrors_deletions() {
            let mut pushed: TrackedPaths = held_back
                .iter()
                .chain(files.iter().map(|file| &file.rel))
                .filter(|rel| desc.mirrors_deletion_of(rel))
                .filter_map(|rel| repo_relative(repo_root, &category_root.join(rel)))
                .collect();
            if source_is_present(desc, claude_dir) {
                let is_artifacts_category = desc.dest == DestRoot::Artifacts;
                if writes && is_artifacts_category {
                    mark_category_synced(&category_root)?;
                }
                pushed.extend(tracked_in_projects_missing_here(
                    desc,
                    claude_dir,
                    filter,
                    &tracked_before,
                    &category_root,
                    repo_root,
                ));
                let not_pushed: Vec<String> =
                    tracked_under(&tracked_before, &category_root, repo_root)
                        .into_iter()
                        .filter(|key| !pushed.contains(key))
                        .collect();
                let category_prefix = repo_relative(repo_root, &category_root).unwrap_or_default();
                pushed.extend(still_present_here(
                    desc,
                    claude_dir,
                    filter,
                    &category_prefix,
                    &not_pushed,
                ));
                pushed.extend(changed_in_repo_since_sync(
                    desc,
                    &tokens,
                    &synced_hashes,
                    repo_root,
                    &not_pushed,
                )?);
                let removed =
                    remove_from_repo(&tracked_before, &pushed, &category_root, repo_root, writes)?;
                counts.deleted += removed.len();
                for path in &removed {
                    report.record(desc.id, ArtifactChangeKind::Deleted, path);
                }
                tracked_now.extend(pushed);
            } else {
                log::info!(
                    "Category {} is not present under {}; its repo copy is left untouched",
                    desc.name,
                    claude_dir.display()
                );
                tracked_now.extend(tracked_under(&tracked_before, &category_root, repo_root));
            }
        }

        for file in files {
            let dest = category_root.join(&file.rel);

            match desc.merge {
                MergeStrategy::UnionJsonl => {
                    let local_text = fs::read_to_string(&file.abs).unwrap_or_default();
                    let existed = dest.is_file();
                    let repo_text = if existed {
                        fs::read_to_string(&dest).unwrap_or_default()
                    } else {
                        String::new()
                    };
                    let (merged, new_lines) = merge_history_lines(&repo_text, &local_text);
                    counts.merged_entries += new_lines;
                    if !existed {
                        write(&dest, merged.as_bytes(), &file.abs)?;
                        counts.added += 1;
                        report.record(desc.id, ArtifactChangeKind::Added, &file.rel);
                    } else if merged != repo_text {
                        write(&dest, merged.as_bytes(), &file.abs)?;
                        counts.modified += 1;
                        report.record(desc.id, ArtifactChangeKind::Modified, &file.rel);
                    } else {
                        counts.unchanged += 1;
                    }
                }
                MergeStrategy::UnionMemoryIndex | MergeStrategy::RawOverwrite => {
                    let read_bytes = fs::read(&file.abs).with_context(|| {
                        format!("Failed to read artifact {}", file.abs.display())
                    })?;
                    let mut src_bytes = if desc.tokenize_paths {
                        tokens.to_repo(&read_bytes)
                    } else {
                        read_bytes
                    };
                    let existed = dest.is_file();
                    let unions_index = is_union_index(desc, &file.rel);
                    if existed && unions_index {
                        let repo_bytes = fs::read(&dest)?;
                        let base = index_base(&synced_indexes, repo_root, &dest);
                        let (merged, _) = merge_memory_index_3way(base, &src_bytes, &repo_bytes);
                        counts.merged_entries += count_new_entries(&repo_bytes, &merged);
                        src_bytes = merged;
                    }
                    if unions_index {
                        let memory_dir = dest.parent().unwrap_or(&category_root);
                        src_bytes = drop_entries_without_file(&src_bytes, memory_dir);
                    }

                    let repo_differs = existed && fs::read(&dest)? != src_bytes;
                    let repo_newer_than_local = repo_differs
                        && !unions_index
                        && only_repo_changed_since_sync(
                            desc,
                            &tokens,
                            &synced_hashes,
                            repo_root,
                            &file.abs,
                            &dest,
                        )?;
                    if !existed {
                        write(&dest, &src_bytes, &file.abs)?;
                        counts.added += 1;
                        report.record(desc.id, ArtifactChangeKind::Added, &file.rel);
                    } else if repo_newer_than_local {
                        log::info!(
                            "{} changed on another machine and not here; the repo copy is kept",
                            file.rel.display()
                        );
                        counts.unchanged += 1;
                    } else if repo_differs {
                        if writes && !unions_index {
                            set_aside_unagreed_repo_version(
                                desc,
                                &tokens,
                                &synced_hashes,
                                repo_root,
                                &dest,
                            )?;
                        }
                        write(&dest, &src_bytes, &file.abs)?;
                        counts.modified += 1;
                        report.record(desc.id, ArtifactChangeKind::Modified, &file.rel);
                    } else {
                        let realigned = if writes {
                            align_executable_bit(&dest, &file.abs)
                        } else {
                            executable_bit_differs(&dest, &file.abs)
                        };
                        if realigned {
                            counts.modified += 1;
                            report.record(desc.id, ArtifactChangeKind::Modified, &file.rel);
                        } else {
                            counts.unchanged += 1;
                        }
                    }
                }
            }
        }

        report.counts.push(counts);
    }

    let tracks_deletions = active_categories(filter).any(|desc| desc.mirrors_deletions());
    if writes && tracks_deletions {
        tracked_now.extend(tracked_for_inactive_categories(
            &tracked_before,
            repo_root,
            filter,
        ));
        tracked::save(claude_dir, repo_root, tracked_now)?;
    }
    Ok(report)
}

fn load_tracked(claude_dir: &Path, repo_root: &Path, filter: &FilterConfig) -> TrackedPaths {
    let mut tracked = tracked::load(claude_dir, repo_root);
    let synced_hashes = tracked::load_synced_hashes(claude_dir, repo_root);
    for desc in active_categories(filter).filter(|desc| desc.mirrors_deletions()) {
        let category_root = category_repo_root(desc, repo_root, filter);
        let category_prefix = repo_relative(repo_root, &category_root).unwrap_or_default();
        for key in synced_hashes.keys() {
            let Ok(rel) = Path::new(key).strip_prefix(&category_prefix) else {
                continue;
            };
            if desc.mirrors_deletion_of(rel) {
                tracked.insert(key.clone());
            }
        }
    }
    tracked
}

fn tracked_in_projects_missing_here(
    desc: &CategoryDescriptor,
    claude_dir: &Path,
    filter: &FilterConfig,
    tracked: &TrackedPaths,
    category_root: &Path,
    repo_root: &Path,
) -> Vec<String> {
    let SourceSpec::Dir(dir) = desc.source else {
        return Vec::new();
    };
    if desc.dest != DestRoot::SessionTree {
        return Vec::new();
    }
    let projects_dir = claude_dir.join(dir);
    let category_prefix = repo_relative(repo_root, category_root).unwrap_or_default();
    tracked_under(tracked, category_root, repo_root)
        .into_iter()
        .filter(|key| {
            let rel = Path::new(key)
                .strip_prefix(&category_prefix)
                .unwrap_or(Path::new(key));
            !project_is_synced_here(filter, &projects_dir, rel)
        })
        .collect()
}

fn project_folder_is_gone(desc: &CategoryDescriptor, category_root: &Path, rel: &Path) -> bool {
    if desc.dest != DestRoot::SessionTree {
        return false;
    }
    let Some((project, _)) = crate::project_map::split_project_path(rel) else {
        return false;
    };
    !category_root.join(project).is_dir()
}

fn project_is_synced_here(filter: &FilterConfig, projects_dir: &Path, rel: &Path) -> bool {
    let Some((project, _)) = crate::project_map::split_project_path(rel) else {
        return false;
    };
    let project_is_synced = crate::project_map::is_synced(filter, project);
    let local_project = crate::project_map::local_project_dir(filter, projects_dir, project);
    project_is_synced && local_project.is_some_and(|dir| dir.is_dir())
}

pub const CATEGORY_MARKER: &str = ".synced";

fn mark_category_synced(category_root: &Path) -> Result<()> {
    let marker = category_root.join(CATEGORY_MARKER);
    if marker.is_file() {
        return Ok(());
    }
    fs::create_dir_all(category_root)?;
    fs::write(&marker, b"").with_context(|| format!("Failed to write {}", marker.display()))?;
    Ok(())
}

fn repo_relative(repo_root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(repo_root).ok()?;
    Some(rel.to_string_lossy().replace('\\', "/"))
}

fn source_is_present(desc: &CategoryDescriptor, claude_dir: &Path) -> bool {
    match desc.source {
        SourceSpec::Files(_) => true,
        SourceSpec::Dir(dir) => claude_dir.join(dir).is_dir(),
    }
}

fn tracked_under(tracked: &TrackedPaths, category_root: &Path, repo_root: &Path) -> Vec<String> {
    let Some(prefix) = repo_relative(repo_root, category_root) else {
        return Vec::new();
    };
    let prefix = format!("{prefix}/");
    tracked
        .iter()
        .filter(|path| path.starts_with(&prefix))
        .cloned()
        .collect()
}

fn still_present_here(
    desc: &CategoryDescriptor,
    claude_dir: &Path,
    filter: &FilterConfig,
    category_prefix: &str,
    not_pushed: &[String],
) -> Vec<String> {
    not_pushed
        .iter()
        .filter(|key| {
            let rel = Path::new(key)
                .strip_prefix(category_prefix)
                .unwrap_or(Path::new(key));
            let never_synced = is_unsafe_rel_path(rel) || is_denied(rel);
            if never_synced || extension_excluded(desc, rel) {
                return false;
            }
            let local_path = local_destination(desc, claude_dir, rel, filter);
            local_path.is_ok_and(|local_path| local_path.is_file())
        })
        .cloned()
        .collect()
}

fn changed_in_repo_since_sync(
    desc: &CategoryDescriptor,
    tokens: &PathTokens,
    synced_hashes: &SyncedHashes,
    repo_root: &Path,
    not_pushed: &[String],
) -> Result<Vec<String>> {
    let mut changed = Vec::new();
    for key in not_pushed {
        let Some(base_hash) = synced_hashes.get(key) else {
            continue;
        };
        let repo_path = repo_root.join(key);
        if !repo_path.is_file() {
            continue;
        }
        let repo_hash = tracked::hash_content(&machine_bytes(desc, tokens, &repo_path)?);
        if repo_hash != *base_hash {
            changed.push(key.clone());
        }
    }
    Ok(changed)
}

fn only_repo_changed_since_sync(
    desc: &CategoryDescriptor,
    tokens: &PathTokens,
    synced_hashes: &SyncedHashes,
    repo_root: &Path,
    local_path: &Path,
    repo_path: &Path,
) -> Result<bool> {
    let Some(key) = repo_relative(repo_root, repo_path) else {
        return Ok(false);
    };
    let Some(base_hash) = synced_hashes.get(&key) else {
        return Ok(false);
    };
    let local_hash = tracked::hash_content(&local_machine_bytes(desc, tokens, local_path)?);
    let repo_hash = tracked::hash_content(&machine_bytes(desc, tokens, repo_path)?);
    let local_unchanged = local_hash == *base_hash;
    let repo_changed = repo_hash != *base_hash;
    Ok(local_unchanged && repo_changed)
}

fn set_aside_unagreed_repo_version(
    desc: &CategoryDescriptor,
    tokens: &PathTokens,
    synced_hashes: &SyncedHashes,
    repo_root: &Path,
    repo_path: &Path,
) -> Result<()> {
    let Some(key) = repo_relative(repo_root, repo_path) else {
        return Ok(());
    };
    let repo_bytes = machine_bytes(desc, tokens, repo_path)?;
    let repo_hash = tracked::hash_content(&repo_bytes);
    let agreed_here = synced_hashes.get(&key) == Some(&repo_hash);
    if agreed_here {
        return Ok(());
    }

    let timestamp = crate::datetime::format_utc(
        time::OffsetDateTime::now_utc(),
        time::macros::format_description!("[year][month][day]-[hour][minute][second]"),
    );
    let copy_path =
        crate::conflict::conflict_copies_root()?.join(format!("{key}.from-repo-{timestamp}"));
    if let Some(copies_dir) = copy_path.parent() {
        fs::create_dir_all(copies_dir)
            .with_context(|| format!("Failed to create {}", copies_dir.display()))?;
    }
    fs::write(&copy_path, &repo_bytes)
        .with_context(|| format!("Failed to write {}", copy_path.display()))?;
    log::warn!(
        "{key} in the repo holds a version this machine never pulled; it is replaced by this \
         machine's version and saved to {}",
        copy_path.display()
    );
    Ok(())
}

fn remove_from_repo(
    tracked_before: &TrackedPaths,
    pushed: &TrackedPaths,
    category_root: &Path,
    repo_root: &Path,
    writes: bool,
) -> Result<Vec<PathBuf>> {
    let mut removed = Vec::new();
    let category_prefix = repo_relative(repo_root, category_root).unwrap_or_default();
    for gone in tracked_under(tracked_before, category_root, repo_root) {
        if pushed.contains(&gone) {
            continue;
        }
        let path = repo_root.join(&gone);
        if path.is_file() {
            if writes {
                fs::remove_file(&path)
                    .with_context(|| format!("Failed to remove {}", path.display()))?;
            }
            let category_relative = Path::new(&gone)
                .strip_prefix(&category_prefix)
                .map(Path::to_path_buf)
                .unwrap_or_default();
            removed.push(category_relative);
        }
    }
    Ok(removed)
}

#[derive(Debug, Clone)]
pub struct PlannedWrite {
    pub category: CategoryId,
    pub local_path: PathBuf,
    pub repo_path: PathBuf,
    pub category_path: PathBuf,
    pub local_hash: Option<String>,
}

#[derive(Debug, Default)]
pub struct PullPlan {
    pub overwrites: Vec<PlannedWrite>,
    pub changed_on_both_sides: Vec<PlannedWrite>,
    pub kept_local: Vec<PlannedWrite>,
    pub can_ask: bool,
    pub creates: Vec<PlannedWrite>,
    pub unions: Vec<PlannedWrite>,
    pub mode_fixes: Vec<PlannedWrite>,
    pub deletes: Vec<PlannedDelete>,
    pub unchanged: usize,
    pub skipped: usize,
    pub unmapped_projects: crate::project_map::SkippedByProject,
    pub tokens: PathTokens,
    pub claude_dir: PathBuf,
    pub repo_root: PathBuf,
    pub merge_tool: String,
    pub prefer_merge_tool: bool,
    pub tracked_after: TrackedPaths,
    pub tracks_deletions: bool,
    pub synced_indexes: SyncedIndexes,
}

#[derive(Debug, Clone)]
pub struct PlannedDelete {
    pub category: CategoryId,
    pub local_path: PathBuf,
    pub category_path: PathBuf,
    pub local_hash: Option<String>,
}

impl PullPlan {
    pub fn is_empty(&self) -> bool {
        self.overwrites.is_empty()
            && self.changed_on_both_sides.is_empty()
            && self.creates.is_empty()
            && self.unions.is_empty()
            && self.mode_fixes.is_empty()
            && self.deletes.is_empty()
    }

    pub fn line_merged_remote_copies(&self) -> Result<Vec<(PathBuf, Vec<u8>)>> {
        self.unions
            .iter()
            .filter(|write| descriptor(write.category).merge == MergeStrategy::UnionJsonl)
            .map(|write| {
                let rendered =
                    machine_bytes(descriptor(write.category), &self.tokens, &write.repo_path)?;
                Ok((write.local_path.clone(), rendered))
            })
            .collect()
    }

    pub fn paths_to_snapshot(&self) -> Vec<PathBuf> {
        let record = tracked::record_path(&self.claude_dir);
        self.overwrites
            .iter()
            .chain(self.changed_on_both_sides.iter())
            .chain(self.unions.iter())
            .map(|w| w.local_path.clone())
            .chain(self.deletes.iter().map(|d| d.local_path.clone()))
            .chain(
                self.indexes_beside_deletes()
                    .filter(|index| index.is_file()),
            )
            .chain(record.is_file().then_some(record))
            .collect()
    }

    fn indexes_beside_deletes(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.deletes
            .iter()
            .filter(|delete| descriptor(delete.category).merge == MergeStrategy::UnionMemoryIndex)
            .filter_map(|delete| delete.local_path.parent())
            .map(|dir| dir.join(MEMORY_INDEX_FILE))
    }

    fn memory_indexes_to_prune(&self) -> std::collections::BTreeSet<PathBuf> {
        let written_indexes = self
            .unions
            .iter()
            .chain(self.creates.iter())
            .filter(|write| descriptor(write.category).merge == MergeStrategy::UnionMemoryIndex)
            .filter(|write| is_memory_index(&write.local_path))
            .map(|write| write.local_path.clone());
        written_indexes
            .chain(self.indexes_beside_deletes())
            .collect()
    }

    pub fn created_paths(&self) -> Vec<String> {
        let record = tracked::record_path(&self.claude_dir);
        let record_is_new = !record.is_file();
        self.creates
            .iter()
            .map(|w| w.local_path.clone())
            .chain(record_is_new.then_some(record))
            .map(|path| path.to_string_lossy().to_string())
            .collect()
    }
}

fn collect_repo_files(
    desc: &CategoryDescriptor,
    repo_root: &Path,
    filter: &FilterConfig,
    skipped: &mut usize,
    report_refusals: bool,
) -> Vec<(PathBuf, PathBuf)> {
    let category_root = category_repo_root(desc, repo_root, filter);
    if !category_root.is_dir() {
        return Vec::new();
    }

    let mut files = Vec::new();
    for entry in walkdir::WalkDir::new(&category_root)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let abs = entry.path();
        let rel = abs
            .strip_prefix(&category_root)
            .unwrap_or(abs)
            .to_path_buf();
        if extension_excluded(desc, &rel) {
            continue;
        }
        if rel == Path::new(CATEGORY_MARKER) {
            continue;
        }
        let is_session_tree = desc.dest == DestRoot::SessionTree;
        let project_is_synced = crate::project_map::is_synced_path(filter, &rel);
        let belongs_to_unsynced_project = is_session_tree && !project_is_synced;
        if belongs_to_unsynced_project {
            continue;
        }
        if is_unsafe_rel_path(&rel) || is_denied(&rel) {
            if report_refusals {
                log::warn!(
                    "Refusing denied/unsafe artifact from sync repo: {}",
                    abs.display()
                );
            }
            *skipped += 1;
            continue;
        }
        files.push((abs.to_path_buf(), rel));
    }
    files
}

enum SkipReason {
    UnmappedProject(String),
    NotRestorable,
}

fn local_destination(
    desc: &CategoryDescriptor,
    claude_dir: &Path,
    rel: &Path,
    filter: &FilterConfig,
) -> Result<PathBuf, SkipReason> {
    match desc.source {
        SourceSpec::Files(list) => list
            .iter()
            .find(|entry| Path::new(entry).file_name() == rel.file_name())
            .map(|entry| claude_dir.join(entry))
            .ok_or(SkipReason::NotRestorable),
        SourceSpec::Dir(dir) => {
            if desc.dest == DestRoot::SessionTree {
                let split = crate::project_map::split_project_path(rel);
                let (project, inside_project) = split.ok_or(SkipReason::NotRestorable)?;
                let projects_dir = claude_dir.join(dir);
                let local_project =
                    crate::project_map::local_project_dir(filter, &projects_dir, project)
                        .ok_or_else(|| SkipReason::UnmappedProject(project.to_string()))?;
                return Ok(local_project.join(inside_project));
            }
            Ok(claude_dir.join(dir).join(rel))
        }
    }
}

fn machine_bytes(
    desc: &CategoryDescriptor,
    tokens: &PathTokens,
    repo_path: &Path,
) -> Result<Vec<u8>> {
    let bytes = fs::read(repo_path)
        .with_context(|| format!("Failed to read artifact {}", repo_path.display()))?;
    if desc.tokenize_paths {
        return Ok(tokens.to_machine(&bytes));
    }
    Ok(bytes)
}

fn local_machine_bytes(
    desc: &CategoryDescriptor,
    tokens: &PathTokens,
    local_path: &Path,
) -> Result<Vec<u8>> {
    let bytes =
        fs::read(local_path).with_context(|| format!("Failed to read {}", local_path.display()))?;
    if desc.tokenize_paths {
        return Ok(tokens.to_machine(&tokens.to_repo(&bytes)));
    }
    Ok(bytes)
}

pub fn record_synced_hashes(
    claude_dir: &Path,
    repo_root: &Path,
    filter: &FilterConfig,
) -> Result<()> {
    let tokens = PathTokens::for_claude_dir(claude_dir);
    let previous = tracked::load_synced_hashes(claude_dir, repo_root);
    let previous_indexes = tracked::load_synced_indexes(claude_dir, repo_root);
    let mut agreed: SyncedHashes = kept_for_inactive_categories(&previous, repo_root, filter);
    let mut agreed_indexes: SyncedIndexes =
        kept_for_inactive_categories(&previous_indexes, repo_root, filter);
    let mut refused = 0;

    for desc in active_categories(filter) {
        for (repo_path, rel) in collect_repo_files(desc, repo_root, filter, &mut refused, false) {
            if desc.merge == MergeStrategy::UnionJsonl {
                continue;
            }
            let Some(key) = repo_relative(repo_root, &repo_path) else {
                continue;
            };
            let Ok(local_path) = local_destination(desc, claude_dir, &rel, filter) else {
                continue;
            };
            let agreed_bytes = read_agreed_bytes(desc, &tokens, &local_path, &repo_path)?;
            if is_union_index(desc, &rel) {
                let agreed_text = agreed_bytes
                    .clone()
                    .and_then(|bytes| String::from_utf8(bytes).ok());
                let last_agreed_text = previous_indexes.get(&key).cloned();
                if let Some(text) = agreed_text.or(last_agreed_text) {
                    agreed_indexes.insert(key.clone(), text);
                }
            }
            let agreed_hash = agreed_bytes.map(|bytes| tracked::hash_content(&bytes));
            let last_agreed_hash = previous.get(&key).cloned();
            if let Some(hash) = agreed_hash.or(last_agreed_hash) {
                agreed.insert(key, hash);
            }
        }
    }

    tracked::save_synced_state(claude_dir, repo_root, agreed, agreed_indexes)
}

fn read_agreed_bytes(
    desc: &CategoryDescriptor,
    tokens: &PathTokens,
    local_path: &Path,
    repo_path: &Path,
) -> Result<Option<Vec<u8>>> {
    let Ok(local_metadata) = fs::metadata(local_path) else {
        return Ok(None);
    };
    let repo_metadata = fs::metadata(repo_path)?;
    let sizes_differ = local_metadata.len() != repo_metadata.len();
    if sizes_differ && !desc.tokenize_paths {
        return Ok(None);
    }

    let local_bytes = local_machine_bytes(desc, tokens, local_path)?;
    let machine_repo_bytes = machine_bytes(desc, tokens, repo_path)?;
    let both_hold_it = local_bytes == machine_repo_bytes;
    Ok(both_hold_it.then_some(local_bytes))
}

pub(crate) fn descriptor(id: CategoryId) -> &'static CategoryDescriptor {
    REGISTRY
        .iter()
        .find(|d| d.id == id)
        .expect("every CategoryId has a registry row")
}

pub fn plan_pull(claude_dir: &Path, repo_root: &Path, filter: &FilterConfig) -> Result<PullPlan> {
    let mut plan = PullPlan {
        tokens: PathTokens::for_claude_dir(claude_dir),
        claude_dir: claude_dir.to_path_buf(),
        repo_root: repo_root.to_path_buf(),
        merge_tool: filter.merge_tool.clone(),
        prefer_merge_tool: filter.prefer_merge_tool,
        tracks_deletions: active_categories(filter).any(|desc| desc.mirrors_deletions()),
        synced_indexes: tracked::load_synced_indexes(claude_dir, repo_root),
        ..Default::default()
    };
    let tracked_before = load_tracked(claude_dir, repo_root, filter);
    let synced_hashes = tracked::load_synced_hashes(claude_dir, repo_root);

    for desc in active_categories(filter) {
        let category_root = category_repo_root(desc, repo_root, filter);
        let mut present: TrackedPaths = TrackedPaths::new();

        for (repo_path, rel) in collect_repo_files(desc, repo_root, filter, &mut plan.skipped, true)
        {
            let local_path = match local_destination(desc, claude_dir, &rel, filter) {
                Ok(local_path) => local_path,
                Err(SkipReason::UnmappedProject(project)) => {
                    plan.skipped += 1;
                    plan.unmapped_projects
                        .entry(project)
                        .or_default()
                        .push(repo_path);
                    continue;
                }
                Err(SkipReason::NotRestorable) => {
                    plan.skipped += 1;
                    log::warn!(
                        "Skipping {} (not a file the {} category restores)",
                        repo_path.display(),
                        desc.name
                    );
                    continue;
                }
            };
            let mirrors_this_deletion = desc.mirrors_deletion_of(&rel);
            if mirrors_this_deletion {
                if let Some(tracked_path) = repo_relative(repo_root, &repo_path) {
                    present.insert(tracked_path);
                }
            }
            let mut write = PlannedWrite {
                category: desc.id,
                local_path: local_path.clone(),
                repo_path: repo_path.clone(),
                category_path: rel.clone(),
                local_hash: None,
            };

            let synced_key = repo_relative(repo_root, &repo_path).unwrap_or_default();
            let last_synced_hash = synced_hashes.get(&synced_key);
            let may_be_deleted_here = mirrors_this_deletion
                && last_synced_hash.is_some()
                && !local_path.is_file()
                && source_is_present(desc, claude_dir);
            if may_be_deleted_here {
                let machine_repo_bytes = machine_bytes(desc, &plan.tokens, &repo_path)?;
                let repo_hash = tracked::hash_content(&machine_repo_bytes);
                let repo_unchanged_since_sync = last_synced_hash == Some(&repo_hash);
                if repo_unchanged_since_sync {
                    plan.kept_local.push(write);
                    continue;
                }
            }

            match desc.merge {
                MergeStrategy::UnionJsonl => {
                    if !local_path.is_file() {
                        plan.creates.push(write);
                        continue;
                    }
                    let local_text = fs::read_to_string(&local_path).unwrap_or_default();
                    let repo_text = fs::read_to_string(&repo_path).unwrap_or_default();
                    let (merged, _) = merge_history_lines(&local_text, &repo_text);
                    if merged != local_text {
                        plan.unions.push(write);
                    } else {
                        plan.unchanged += 1;
                    }
                }
                MergeStrategy::UnionMemoryIndex if is_memory_index(&rel) => {
                    if !local_path.is_file() {
                        plan.creates.push(write);
                        continue;
                    }
                    let local_bytes = fs::read(&local_path)?;
                    let repo_bytes = machine_bytes(desc, &plan.tokens, &repo_path)?;
                    let base = index_base(&plan.synced_indexes, repo_root, &repo_path);
                    let (merged, _) = merge_memory_index_3way(base, &local_bytes, &repo_bytes);
                    if merged != local_bytes {
                        plan.unions.push(write);
                    } else {
                        plan.unchanged += 1;
                    }
                }
                MergeStrategy::UnionMemoryIndex | MergeStrategy::RawOverwrite => {
                    if !local_path.is_file() {
                        plan.creates.push(write);
                        continue;
                    }
                    let local_bytes = local_machine_bytes(desc, &plan.tokens, &local_path)?;
                    let machine_repo_bytes = machine_bytes(desc, &plan.tokens, &repo_path)?;
                    if local_bytes != machine_repo_bytes {
                        let repo_hash = tracked::hash_content(&machine_repo_bytes);
                        let local_hash = tracked::hash_content(&local_bytes);
                        let (repo_changed, local_changed) = match last_synced_hash {
                            Some(base_hash) => (repo_hash != *base_hash, local_hash != *base_hash),
                            None => (true, true),
                        };
                        write.local_hash = hash_of_file(&local_path);
                        if !repo_changed {
                            plan.kept_local.push(write);
                        } else if !local_changed {
                            plan.overwrites.push(write);
                        } else {
                            plan.changed_on_both_sides.push(write);
                        }
                    } else {
                        let missing_executable_bit =
                            executable_bit_differs(&local_path, &repo_path);
                        if missing_executable_bit {
                            plan.mode_fixes.push(write);
                        } else {
                            plan.unchanged += 1;
                        }
                    }
                }
            }
        }

        if !desc.mirrors_deletions() {
            continue;
        }

        if !category_root.is_dir() {
            log::info!(
                "Category {} is not present in {}; local files are left alone",
                desc.name,
                repo_root.display()
            );
            plan.tracked_after
                .extend(tracked_under(&tracked_before, &category_root, repo_root));
            continue;
        }

        let not_synced_here = tracked_in_projects_missing_here(
            desc,
            claude_dir,
            filter,
            &tracked_before,
            &category_root,
            repo_root,
        );
        plan.tracked_after.extend(not_synced_here.iter().cloned());

        for gone in tracked_under(&tracked_before, &category_root, repo_root) {
            let left_alone = present.contains(&gone) || not_synced_here.contains(&gone);
            if left_alone {
                continue;
            }
            let rel = Path::new(&gone)
                .strip_prefix(repo_relative(repo_root, &category_root).unwrap_or_default())
                .map(Path::to_path_buf)
                .unwrap_or_default();
            if is_unsafe_rel_path(&rel) || is_denied(&rel) {
                log::warn!("Refusing denied/unsafe tracked path: {gone}");
                plan.skipped += 1;
                continue;
            }
            let project_left_the_repo = project_folder_is_gone(desc, &category_root, &rel);
            if project_left_the_repo {
                continue;
            }
            let Ok(local_path) = local_destination(desc, claude_dir, &rel, filter) else {
                continue;
            };
            if !local_path.is_file() {
                continue;
            }
            let local_hash = tracked::hash_content(&fs::read(&local_path)?);
            let edited_here_since_sync = match synced_hashes.get(&gone) {
                Some(base_hash) => local_hash != *base_hash,
                None => true,
            };
            if edited_here_since_sync {
                log::warn!(
                    "{} was deleted on another machine but may have changed here since the \
                     last sync; kept, \
                     the next push brings it back unless a .gitignore excludes it",
                    local_path.display()
                );
            } else {
                plan.deletes.push(PlannedDelete {
                    category: desc.id,
                    local_path,
                    category_path: rel,
                    local_hash: Some(local_hash),
                });
            }
        }
        plan.tracked_after.extend(present);
    }

    plan.tracked_after.extend(tracked_for_inactive_categories(
        &tracked_before,
        repo_root,
        filter,
    ));
    Ok(plan)
}

pub fn apply_pull(plan: &PullPlan, interactive: bool) -> Result<ArtifactReport> {
    use std::collections::HashMap;

    let mut by_category: HashMap<CategoryId, CategoryCounts> = HashMap::new();
    fn counts_for(
        map: &mut HashMap<CategoryId, CategoryCounts>,
        id: CategoryId,
    ) -> &mut CategoryCounts {
        map.entry(id)
            .or_insert_with(move || CategoryCounts::new(id))
    }

    let mut report = ArtifactReport::default();
    let prompt_overwrites = interactive && plan.can_ask;

    for write in &plan.creates {
        let bytes = machine_bytes(descriptor(write.category), &plan.tokens, &write.repo_path)?;
        let written = write_planned(
            &write.local_path,
            &bytes,
            &write.local_hash,
            &write.repo_path,
        )?;
        if !written {
            counts_for(&mut by_category, write.category).skipped += 1;
            continue;
        }
        counts_for(&mut by_category, write.category).added += 1;
        report.record(
            write.category,
            ArtifactChangeKind::Added,
            &write.category_path,
        );
    }

    for write in &plan.overwrites {
        let bytes = machine_bytes(descriptor(write.category), &plan.tokens, &write.repo_path)?;
        let bytes = if prompt_overwrites {
            let question = format!("'{}' differs:", write.category_path.display());
            let resolved = crate::merge_tool::resolve_overwrite(
                &plan.merge_tool,
                plan.prefer_merge_tool,
                &question,
                &write.local_path,
                &bytes,
            )?;
            match resolved {
                Some(resolved) => resolved,
                None => {
                    counts_for(&mut by_category, write.category).skipped += 1;
                    continue;
                }
            }
        } else {
            bytes
        };
        let written = write_planned(
            &write.local_path,
            &bytes,
            &write.local_hash,
            &write.repo_path,
        )?;
        if !written {
            counts_for(&mut by_category, write.category).skipped += 1;
            continue;
        }
        counts_for(&mut by_category, write.category).modified += 1;
        report.record(
            write.category,
            ArtifactChangeKind::Modified,
            &write.category_path,
        );
    }

    for write in &plan.changed_on_both_sides {
        let remote_bytes =
            machine_bytes(descriptor(write.category), &plan.tokens, &write.repo_path)?;
        let local_bytes = fs::read(&write.local_path)
            .with_context(|| format!("Failed to read {}", write.local_path.display()))?;
        let later_dates_merged = keep_later_timestamps(&local_bytes, &remote_bytes);
        let settled = match later_dates_merged {
            Some(merged) => Some(merged),
            None if plan.can_ask => {
                let question =
                    format!("'{}' changed on both sides:", write.category_path.display());
                crate::merge_tool::resolve_overwrite(
                    &plan.merge_tool,
                    plan.prefer_merge_tool,
                    &question,
                    &write.local_path,
                    &remote_bytes,
                )?
            }
            None => {
                log::warn!(
                    "{} changed here and on another machine; kept this machine's version, \
                     the next push sends it",
                    write.local_path.display()
                );
                None
            }
        };
        let Some(bytes) = settled else {
            counts_for(&mut by_category, write.category).skipped += 1;
            continue;
        };
        let local_already_holds_it = bytes == local_bytes;
        if local_already_holds_it {
            continue;
        }
        let written = write_planned(
            &write.local_path,
            &bytes,
            &write.local_hash,
            &write.repo_path,
        )?;
        if !written {
            counts_for(&mut by_category, write.category).skipped += 1;
            continue;
        }
        counts_for(&mut by_category, write.category).modified += 1;
        report.record(
            write.category,
            ArtifactChangeKind::Modified,
            &write.category_path,
        );
    }

    for write in &plan.unions {
        let desc = descriptor(write.category);
        let repo_bytes = machine_bytes(desc, &plan.tokens, &write.repo_path)?;
        let base = index_base(&plan.synced_indexes, &plan.repo_root, &write.repo_path);
        let merge = |local_bytes: &[u8]| match desc.merge {
            MergeStrategy::UnionMemoryIndex => {
                merge_memory_index_3way(base, local_bytes, &repo_bytes)
            }
            _ => {
                let (text, lines) = merge_history_lines(
                    &String::from_utf8_lossy(local_bytes),
                    &String::from_utf8_lossy(&repo_bytes),
                );
                (text.into_bytes(), lines)
            }
        };
        let new_entries = match write_merged(&write.local_path, &write.repo_path, merge)? {
            MergeOutcome::Written(new_entries) => new_entries,
            MergeOutcome::AlreadyMerged => continue,
            MergeOutcome::KeptChanging => {
                warn_kept_changing(&write.local_path);
                counts_for(&mut by_category, write.category).skipped += 1;
                continue;
            }
            MergeOutcome::LinkTargetMissing => {
                counts_for(&mut by_category, write.category).skipped += 1;
                continue;
            }
        };
        let counts = counts_for(&mut by_category, write.category);
        counts.modified += 1;
        counts.merged_entries += new_entries;
        report.record(
            write.category,
            ArtifactChangeKind::Modified,
            &write.category_path,
        );
    }

    for write in &plan.mode_fixes {
        if prompt_overwrites && !confirm_executable(&write.local_path) {
            counts_for(&mut by_category, write.category).skipped += 1;
            continue;
        }
        let realigned = align_executable_bit(&write.local_path, &write.repo_path);
        if realigned {
            counts_for(&mut by_category, write.category).modified += 1;
            report.record(
                write.category,
                ArtifactChangeKind::Modified,
                &write.category_path,
            );
        }
    }

    let mut confirmed_deletes = Vec::new();
    for delete in &plan.deletes {
        if prompt_overwrites && !confirm_deletion(&delete.local_path) {
            counts_for(&mut by_category, delete.category).skipped += 1;
            continue;
        }
        confirmed_deletes.push(delete);
    }
    let still_here: Vec<_> = confirmed_deletes
        .iter()
        .filter(|delete| delete.local_path.is_file())
        .collect();
    let still_here_paths: Vec<&Path> = still_here
        .iter()
        .map(|delete| delete.local_path.as_path())
        .collect();
    let removed = live_file::remove_unless_changed(&still_here_paths, |index, set_aside| {
        !changed_since_planned(set_aside, &still_here[index].local_hash)
    })?;
    let kept: std::collections::HashSet<&Path> = still_here_paths
        .iter()
        .zip(removed)
        .filter(|(_, removed)| !removed)
        .map(|(path, _)| *path)
        .collect();
    for delete in confirmed_deletes {
        let is_kept = kept.contains(delete.local_path.as_path());
        if is_kept {
            warn_kept_after_planning(&delete.local_path);
            counts_for(&mut by_category, delete.category).skipped += 1;
            continue;
        }
        counts_for(&mut by_category, delete.category).deleted += 1;
        report.record(
            delete.category,
            ArtifactChangeKind::Deleted,
            &delete.category_path,
        );
    }

    for index in plan.memory_indexes_to_prune() {
        let memory_dir = index.parent().unwrap_or(&plan.claude_dir);
        let prune = |bytes: &[u8]| (drop_entries_without_file(bytes, memory_dir), 0);
        let outcome = write_merged(&index, &index, prune)?;
        if outcome == MergeOutcome::KeptChanging {
            warn_kept_changing(&index);
        }
    }

    if plan.tracks_deletions {
        tracked::save(
            &plan.claude_dir,
            &plan.repo_root,
            plan.tracked_after.clone(),
        )?;
    }

    report.counts = by_category.into_values().collect();
    report.counts.sort_by_key(|c| c.category as usize);
    Ok(report)
}

fn confirm_executable(local_path: &Path) -> bool {
    let file_name = local_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| local_path.display().to_string());
    inquire::Confirm::new(&format!("Make '{file_name}' executable here too?"))
        .with_default(true)
        .prompt()
        .unwrap_or(false)
}

fn confirm_deletion(local_path: &Path) -> bool {
    let file_name = local_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| local_path.display().to_string());
    inquire::Confirm::new(&format!("Delete '{file_name}' here too?"))
        .with_default(true)
        .with_help_message("No: the next push restores it")
        .prompt()
        .unwrap_or(false)
}

const IGNORE_GLOBS: &[&str] = &[
    ".credentials.json",
    "settings.local.json",
    ".claude.json",
    "*.pem",
    "*.key",
    ".env*",
    "daemon*",
    "stats-cache.json",
    ".last-update-result.json",
    "mcp-needs-auth-cache.json",
    "shell-snapshots/",
    "session-env/",
    "file-history/",
    "paste-cache/",
    "statsig/",
    "backups/",
    "sessions/",
    "**/cache/",
    "**/debug/",
    "**/.trash/",
];

const IGNORE_BLOCK_START: &str = "# >>> claude-code-sync managed block — do not edit inside";
const IGNORE_BLOCK_END: &str = "# <<< claude-code-sync managed block";

fn ignore_block() -> String {
    let mut block = String::new();
    block.push_str(IGNORE_BLOCK_START);
    block.push('\n');
    for glob in IGNORE_GLOBS {
        block.push_str(glob);
        block.push('\n');
    }
    block.push_str(IGNORE_BLOCK_END);
    block.push('\n');
    block
}

pub fn ensure_ignore_files(repo_root: &Path) -> Result<bool> {
    let path = repo_root.join(".gitignore");
    let existing = if path.is_file() {
        fs::read_to_string(&path)?
    } else {
        String::new()
    };

    let block = ignore_block();

    let updated = if let (Some(start), Some(end)) = (
        existing.find(IGNORE_BLOCK_START),
        existing.find(IGNORE_BLOCK_END),
    ) {
        let end = end + IGNORE_BLOCK_END.len();
        let end = if existing[end..].starts_with('\n') {
            end + 1
        } else {
            end
        };
        format!("{}{}{}", &existing[..start], block, &existing[end..])
    } else if existing.is_empty() {
        block
    } else {
        let sep = if existing.ends_with('\n') {
            "\n"
        } else {
            "\n\n"
        };
        format!("{existing}{sep}{block}")
    };

    if updated == existing {
        return Ok(false);
    }
    fs::write(&path, updated)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn history_line(timestamp: u64, display: &str) -> String {
        format!("{{\"display\":\"{display}\",\"timestamp\":{timestamp}}}\n")
    }

    #[test]
    fn a_line_appended_during_the_history_merge_survives_it() {
        let dir = tempfile::tempdir().unwrap();
        let history = dir.path().join("history.jsonl");
        fs::write(&history, history_line(1000, "local")).unwrap();
        let remote = history_line(2000, "remote");
        let live = history_line(3000, "live session");
        let merge = |local: &[u8]| {
            let (text, lines) = merge_history_lines(&String::from_utf8_lossy(local), &remote);
            (text.into_bytes(), lines)
        };
        let mut appended_once = false;
        let append_live_line = |_| {
            if appended_once {
                return;
            }
            appended_once = true;
            let mut text = fs::read_to_string(&history).unwrap();
            text.push_str(&live);
            fs::write(&history, text).unwrap();
        };

        let outcome = write_merged_with(&history, &history, merge, append_live_line).unwrap();

        assert_eq!(outcome, MergeOutcome::Written(1));
        let merged = fs::read_to_string(&history).unwrap();
        assert!(merged.contains("\"local\""), "{merged}");
        assert!(merged.contains("\"remote\""), "{merged}");
        assert!(merged.contains("\"live session\""), "{merged}");
    }

    #[test]
    fn an_edit_saved_while_a_pulled_file_replaces_it_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        fs::write(&settings, "{\"local\":1}\n").unwrap();
        let planned_hash = hash_of_file(&settings);
        let mut saved = false;
        let save_like_claude_code = |step| {
            if step != live_file::Step::BeforeReplace || saved {
                return;
            }
            saved = true;
            let staged = dir.path().join("settings.json.tmp");
            fs::write(&staged, "{\"edited\":1}\n").unwrap();
            fs::rename(&staged, &settings).unwrap();
        };

        let written = write_planned_with(
            &settings,
            b"{\"remote\":1}\n",
            &planned_hash,
            &settings,
            save_like_claude_code,
        )
        .unwrap();

        assert!(!written);
        assert_eq!(fs::read_to_string(&settings).unwrap(), "{\"edited\":1}\n");
    }

    #[test]
    fn a_file_created_here_while_the_pull_creates_it_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join("agents").join("reviewer.md");
        let pulled = dir.path().join("repo-reviewer.md");
        fs::write(&pulled, "pulled\n").unwrap();
        let mut created = false;
        let create_like_claude_code = |step| {
            if step != live_file::Step::BeforeWrite || created {
                return;
            }
            created = true;
            fs::create_dir_all(agent.parent().unwrap()).unwrap();
            fs::write(&agent, "written here\n").unwrap();
        };

        let written =
            write_planned_with(&agent, b"pulled\n", &None, &pulled, create_like_claude_code)
                .unwrap();

        assert!(created);
        assert!(!written);
        assert_eq!(fs::read_to_string(&agent).unwrap(), "written here\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_pulled_file_behind_a_symlink_goes_to_the_link_target() {
        let dir = tempfile::tempdir().unwrap();
        let dotfiles = dir.path().join("dotfiles");
        let claude_dir = dir.path().join("claude");
        fs::create_dir_all(&dotfiles).unwrap();
        fs::create_dir_all(&claude_dir).unwrap();
        let target = dotfiles.join("settings.json");
        let settings = claude_dir.join("settings.json");
        fs::write(&target, "{\"local\":1}\n").unwrap();
        std::os::unix::fs::symlink(&target, &settings).unwrap();
        let planned_hash = hash_of_file(&settings);

        let written =
            write_planned(&settings, b"{\"remote\":1}\n", &planned_hash, &target).unwrap();

        assert!(written);
        let is_link = fs::symlink_metadata(&settings)
            .unwrap()
            .file_type()
            .is_symlink();
        assert!(is_link, "the pull replaced the link with a regular file");
        assert_eq!(fs::read_to_string(&target).unwrap(), "{\"remote\":1}\n");
    }

    #[test]
    fn a_file_that_never_settles_is_left_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let index = dir.path().join(MEMORY_INDEX_FILE);
        fs::write(&index, "- [A](a.md) a\n").unwrap();
        let mut writes = 0;
        let keep_writing = |_| {
            writes += 1;
            fs::write(&index, format!("- [A](a.md) a\n- [L{writes}](l.md) l\n")).unwrap();
        };
        let add_remote_entry = |local: &[u8]| {
            let mut merged = local.to_vec();
            merged.extend_from_slice(b"- [R](r.md) r\n");
            (merged, 1)
        };

        let outcome = write_merged_with(&index, &index, add_remote_entry, keep_writing).unwrap();

        assert_eq!(outcome, MergeOutcome::KeptChanging);
        let last_write = format!("- [A](a.md) a\n- [L{}](l.md) l\n", live_file::MAX_ATTEMPTS);
        assert_eq!(fs::read_to_string(&index).unwrap(), last_write);
    }
}
