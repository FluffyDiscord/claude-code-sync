use anyhow::{Context, Result};
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tempfile::{NamedTempFile, TempPath};

pub(crate) const MAX_ATTEMPTS: usize = 5;
const WAIT_FOR_LATE_WRITERS: std::time::Duration = std::time::Duration::from_millis(10);
const WAIT_FOR_LOCK: std::time::Duration = std::time::Duration::from_millis(50);
const CLAUDE_CODE_LOCK_IS_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(10);
const PROMPT_HISTORY_FILE: &str = "history.jsonl";
const TRANSCRIPT_EXTENSION: &str = "jsonl";
const CLAUDE_CODE_LOCK_SUFFIX: &str = ".lock";
const SET_ASIDE_SUFFIX: &str = ".sync-aside";
const REPLACED_SUFFIX: &str = ".sync-replaced";
const KEPT_SUFFIX: &str = ".sync-kept-";
const KEPT_NAME_RANDOM_LENGTH: usize = 6;
const DISPLACED_SUFFIX: &str = ".replaced";
const FILESYSTEM_CHECK_NAME: &str = "claude-code-sync-check";
const ATOMIC_SWAPS: &str = "atomic file swaps";
const NO_CLOBBER_RENAMES: &str = "renames that never overwrite";
const SUPPORTED_FILESYSTEMS: &str = "ext4, btrfs, xfs, tmpfs, APFS or NTFS";
#[cfg(target_os = "linux")]
const PROCESS_TABLE: &str = "/proc";
#[cfg(target_os = "linux")]
const DESCRIPTOR_FLAGS_FIELD: &str = "flags:";
#[cfg(target_os = "linux")]
const OPEN_ACCESS_MODE: u32 = 0o3;
#[cfg(target_os = "linux")]
const OPENED_READ_ONLY: u32 = 0;

pub(crate) enum Edit {
    Keep,
    Replace(Vec<u8>),
    ReadAgain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Written,
    Kept,
    KeptChanging,
    LinkTargetMissing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    BeforeWrite,
    BeforeReplace,
    AfterReplace,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClaudeCodeWrites {
    AppendedLines,
    AppendedLinesUnderItsLock,
    WholeFile,
}

#[derive(Clone, Copy)]
enum LeftBehind {
    SetAside,
    ReplacedCopy,
}

impl LeftBehind {
    fn suffix(self) -> &'static str {
        match self {
            LeftBehind::SetAside => SET_ASIDE_SUFFIX,
            LeftBehind::ReplacedCopy => REPLACED_SUFFIX,
        }
    }
}

struct Held {
    file: File,
    content: Vec<u8>,
}

struct Writers {
    were_open: HashSet<PathBuf>,
    still_open: HashSet<PathBuf>,
}

struct Lock {
    directory: PathBuf,
}

impl Drop for Lock {
    fn drop(&mut self) {
        let removed = std::fs::remove_dir(&self.directory);
        if let Err(error) = removed {
            log::warn!("Failed to remove {}: {error}", self.directory.display());
        }
    }
}

pub(crate) struct SetAside {
    path: PathBuf,
    pub(crate) moved_to: PathBuf,
}

impl SetAside {
    fn is_written_again(&self) -> bool {
        self.path.symlink_metadata().is_ok()
    }

    pub(crate) fn delete(self) -> Result<()> {
        std::fs::remove_file(&self.moved_to).with_context(|| {
            format!(
                "Failed to delete {}; it is kept as {}",
                self.path.display(),
                self.moved_to.display()
            )
        })
    }

    pub(crate) fn put_back(self) -> Result<()> {
        resolve_left_behind(&self.moved_to, &self.path, LeftBehind::SetAside)
    }
}

pub(crate) fn find_unchanged_and_left_alone(
    set_asides: &[&SetAside],
    mut is_unchanged: impl FnMut(usize, &SetAside) -> bool,
) -> Vec<bool> {
    let moved_to = set_asides
        .iter()
        .map(|set_aside| set_aside.moved_to.clone())
        .collect();
    let first_look = wait_for_writers_to_close(moved_to);
    let candidates: Vec<bool> = set_asides
        .iter()
        .enumerate()
        .map(|(index, set_aside)| {
            let is_open = first_look.still_open.contains(&set_aside.moved_to);
            let is_left_alone = !is_open && !set_aside.is_written_again();
            is_left_alone && is_unchanged(index, set_aside)
        })
        .collect();

    let was_open = |set_aside: &SetAside| first_look.were_open.contains(&set_aside.moved_to);
    let look_again = set_asides
        .iter()
        .zip(&candidates)
        .filter(|(set_aside, is_candidate)| **is_candidate && was_open(set_aside))
        .map(|(set_aside, _)| set_aside.moved_to.clone())
        .collect();
    let second_look = wait_for_writers_to_close(look_again);
    set_asides
        .iter()
        .zip(candidates)
        .map(|(set_aside, is_candidate)| {
            let is_open = second_look.still_open.contains(&set_aside.moved_to);
            is_candidate && !is_open && !set_aside.is_written_again()
        })
        .collect()
}

pub(crate) fn is_left_behind_by_a_run(file_name: &str) -> bool {
    let name = file_name
        .strip_suffix(DISPLACED_SUFFIX)
        .unwrap_or(file_name);
    let is_moved = [SET_ASIDE_SUFFIX, REPLACED_SUFFIX]
        .iter()
        .any(|suffix| name.ends_with(suffix));
    is_moved || is_kept_name(name)
}

fn is_kept_name(name: &str) -> bool {
    let Some(random_start) = name.len().checked_sub(KEPT_NAME_RANDOM_LENGTH) else {
        return false;
    };
    let Some((name_start, random)) = name.split_at_checked(random_start) else {
        return false;
    };
    let is_random = random.bytes().all(|byte| byte.is_ascii_alphanumeric());
    is_random && name_start.ends_with(KEPT_SUFFIX)
}

pub(crate) fn check_filesystems(directories: impl IntoIterator<Item = PathBuf>) -> Result<()> {
    let mut checked_filesystems = HashSet::new();
    for directory in directories {
        let Ok(directory) = directory.canonicalize() else {
            continue;
        };
        let filesystem = identify_filesystem(&directory)
            .with_context(|| format!("Failed to read {}", directory.display()))?;
        let is_unchecked = checked_filesystems.insert(filesystem);
        if is_unchecked {
            check_filesystem(&directory)?;
        }
    }
    Ok(())
}

#[cfg(unix)]
fn identify_filesystem(directory: &Path) -> std::io::Result<u64> {
    use std::os::unix::fs::MetadataExt;

    #[cfg(test)]
    if tests::lacks_exchange(directory) {
        return Ok(tests::FILESYSTEM_WITHOUT_EXCHANGE);
    }
    Ok(std::fs::metadata(directory)?.dev())
}

#[cfg(not(unix))]
fn identify_filesystem(canonical_directory: &Path) -> std::io::Result<PathBuf> {
    #[cfg(test)]
    if tests::lacks_exchange(canonical_directory) {
        return Ok(canonical_directory.to_path_buf());
    }
    let volume = canonical_directory.components().next();
    Ok(volume
        .map(|volume| PathBuf::from(volume.as_os_str()))
        .unwrap_or_default())
}

fn check_filesystem(directory: &Path) -> Result<()> {
    let first = create_check_file(directory)?;
    let second = create_check_file(directory)?;
    exchange(&first, &second)?;
    let moved = move_unless_taken(&first, &second);
    match moved {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.into()),
        Ok(()) => Err(refuse_filesystem(directory, NO_CLOBBER_RENAMES).into()),
    }
}

fn create_check_file(directory: &Path) -> Result<TempPath> {
    let mut name_start = std::ffi::OsString::from(FILESYSTEM_CHECK_NAME);
    name_start.push(KEPT_SUFFIX);
    let created = tempfile::Builder::new()
        .prefix(&name_start)
        .rand_bytes(KEPT_NAME_RANDOM_LENGTH)
        .tempfile_in(directory)
        .with_context(|| format!("Failed to create a file in {}", directory.display()))?;
    Ok(created.into_temp_path())
}

fn refuse_filesystem(directory: &Path, missing: &str) -> std::io::Error {
    let refusal = format!(
        "{} is on a filesystem without {missing} (FAT or exFAT?). \
         claude-code-sync needs {SUPPORTED_FILESYSTEMS}.",
        directory.display()
    );
    std::io::Error::new(ErrorKind::Unsupported, refusal)
}

fn refuse_if_unsupported(error: std::io::Error, path: &Path, missing: &str) -> std::io::Error {
    let is_unsupported = matches!(
        error.kind(),
        ErrorKind::Unsupported | ErrorKind::InvalidInput
    );
    if !is_unsupported {
        return error;
    }
    refuse_filesystem(find_parent(path), missing)
}

pub(crate) fn wait_for_late_writers(step: Step) {
    if step == Step::AfterReplace {
        std::thread::sleep(WAIT_FOR_LATE_WRITERS);
    }
}

pub(crate) fn rewrite(
    path: &Path,
    edit: impl FnMut(Option<&[u8]>) -> Result<Edit>,
) -> Result<Outcome> {
    rewrite_with(path, edit, wait_for_late_writers)
}

pub(crate) fn rewrite_with(
    path: &Path,
    mut edit: impl FnMut(Option<&[u8]>) -> Result<Edit>,
    mut on_step: impl FnMut(Step),
) -> Result<Outcome> {
    let claude_code_writes = find_how_claude_code_writes(path);
    let followed = follow_symlink(path);
    let link_target = match followed {
        Ok(link_target) => link_target,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            log::warn!("Skipped {}: link target missing", path.display());
            return Ok(Outcome::LinkTargetMissing);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to follow {}", path.display()))
        }
    };
    let path = link_target.as_deref().unwrap_or(path);
    let takes_lock = claude_code_writes == ClaudeCodeWrites::AppendedLinesUnderItsLock;

    for _ in 0..MAX_ATTEMPTS {
        let lock = if takes_lock {
            take_claude_codes_lock(path)?
        } else {
            None
        };
        let is_locked_by_claude_code = takes_lock && lock.is_none();
        if is_locked_by_claude_code {
            std::thread::sleep(WAIT_FOR_LOCK);
            continue;
        }

        let held = open_and_read(path)?;
        let held_content = held.as_ref().map(|held| held.content.as_slice());
        let edited = edit(held_content)?;
        let content = match edited {
            Edit::Keep => return Ok(Outcome::Kept),
            Edit::ReadAgain => continue,
            Edit::Replace(content) => content,
        };
        let is_unchanged = held_content == Some(content.as_slice());
        if is_unchanged {
            return Ok(Outcome::Kept);
        }

        on_step(Step::BeforeWrite);
        let written = match held {
            Some(held) => write_over(path, claude_code_writes, held, &content, &mut on_step)?,
            None => create_unless_present(path, &content)?,
        };
        if written {
            return Ok(Outcome::Written);
        }
    }

    Ok(Outcome::KeptChanging)
}

pub(crate) fn set_aside(path: &Path) -> Result<SetAside> {
    let moved_to = name_left_behind(path, LeftBehind::SetAside);
    let moved = move_unless_taken(path, &moved_to);
    let moved = match moved {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            resolve_left_behind(&moved_to, path, LeftBehind::SetAside)?;
            move_unless_taken(path, &moved_to)
        }
        moved => moved,
    };
    moved.with_context(|| format!("Failed to move {} aside", path.display()))?;
    Ok(SetAside {
        path: path.to_path_buf(),
        moved_to,
    })
}

pub fn put_back_files_set_aside(directory: &Path, max_depth: usize) {
    let left_behind_files = walkdir::WalkDir::new(directory)
        .max_depth(max_depth)
        .follow_links(false)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| !entry.file_type().is_dir())
        .map(walkdir::DirEntry::into_path)
        .filter_map(|left_behind| {
            let (original, kind) = find_original(&left_behind)?;
            Some((left_behind, original, kind))
        });
    for (left_behind, original, kind) in left_behind_files {
        let resolved = resolve_left_behind(&left_behind, &original, kind);
        match resolved {
            Ok(()) => log::info!("Cleaned up {}", left_behind.display()),
            Err(error) => log::warn!("{error:#}"),
        }
    }
}

fn find_original(left_behind: &Path) -> Option<(PathBuf, LeftBehind)> {
    let name = left_behind.to_str()?;
    [LeftBehind::SetAside, LeftBehind::ReplacedCopy]
        .into_iter()
        .find_map(|kind| {
            let original = name.strip_suffix(kind.suffix())?;
            Some((PathBuf::from(original), kind))
        })
}

fn resolve_left_behind(left_behind: &Path, original: &Path, kind: LeftBehind) -> Result<()> {
    let moved_back = move_unless_taken(left_behind, original);
    let error = match moved_back {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    let is_taken = error.kind() == ErrorKind::AlreadyExists;
    if !is_taken {
        return Err(error).with_context(|| {
            format!(
                "{} could not be put back; it is kept as {}",
                original.display(),
                left_behind.display()
            )
        });
    }
    resolve_beside_written_again(left_behind, original, kind)
}

fn resolve_beside_written_again(left_behind: &Path, path: &Path, kind: LeftBehind) -> Result<()> {
    let claude_code_writes = find_how_claude_code_writes(path);
    let is_held = is_held_by(path, left_behind, claude_code_writes);
    if is_held {
        return delete_unless_open_for_writing(left_behind);
    }
    let is_set_aside = matches!(kind, LeftBehind::SetAside);
    let joins_history = is_set_aside && claude_code_writes != ClaudeCodeWrites::WholeFile;
    if !joins_history {
        return keep_under_unique_name(left_behind, path);
    }
    put_back(left_behind, path, &[], claude_code_writes)
}

fn is_held_by(original: &Path, left_behind: &Path, claude_code_writes: ClaudeCodeWrites) -> bool {
    let Ok(current) = std::fs::read(original) else {
        return false;
    };
    let Ok(kept) = std::fs::read(left_behind) else {
        return false;
    };
    if claude_code_writes == ClaudeCodeWrites::WholeFile {
        return current == kept;
    }
    let live_lines: HashSet<&[u8]> = split_normalized_lines(&current).collect();
    let mut kept_lines = split_normalized_lines(&kept);
    kept_lines.all(|line| live_lines.contains(line))
}

fn split_normalized_lines(content: &[u8]) -> impl Iterator<Item = &[u8]> {
    content
        .split(|byte| *byte == b'\n')
        .map(<[u8]>::trim_ascii)
        .filter(|line| !line.is_empty())
}

fn delete_unless_open_for_writing(left_behind: &Path) -> Result<()> {
    let writers_closed = are_writers_closed(left_behind);
    if !writers_closed {
        log::info!(
            "Kept {} for the next run: it is still open for writing",
            left_behind.display()
        );
        return Ok(());
    }
    std::fs::remove_file(left_behind)
        .with_context(|| format!("Failed to delete {}", left_behind.display()))
}

fn keep_under_unique_name(other_version: &Path, path: &Path) -> Result<()> {
    let mut name_start = path.file_name().unwrap_or_default().to_os_string();
    name_start.push(KEPT_SUFFIX);
    let renamed = tempfile::Builder::new()
        .prefix(&name_start)
        .rand_bytes(KEPT_NAME_RANDOM_LENGTH)
        .make_in(find_parent(path), |unique_name| {
            move_unless_taken(other_version, unique_name)
        })
        .with_context(|| {
            format!(
                "{} changed while it was being written; its other version is kept as {}",
                path.display(),
                other_version.display()
            )
        })?;
    let (_, mut kept_as) = renamed.into_parts();
    kept_as.disable_cleanup(true);
    log::warn!(
        "{} changed while it was being written; its other version is kept as {}. \
         Compare the two and delete that copy once nothing in it is missing",
        path.display(),
        kept_as.display()
    );
    Ok(())
}

fn name_left_behind(path: &Path, kind: LeftBehind) -> PathBuf {
    let mut left_behind = path.as_os_str().to_owned();
    left_behind.push(kind.suffix());
    PathBuf::from(left_behind)
}

fn move_unless_taken(from: &Path, to: &Path) -> std::io::Result<()> {
    let renamed = rename_unless_taken(from, to);
    renamed.map_err(|error| refuse_if_unsupported(error, to, NO_CLOBBER_RENAMES))
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn rename_unless_taken(from: &Path, to: &Path) -> std::io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};

    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(std::io::Error::from)
}

#[cfg(windows)]
fn rename_unless_taken(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut moved = TempPath::try_from_path(from)?;
    moved.disable_cleanup(true);
    moved.persist_noclobber(to).map_err(|error| error.error)
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    windows
)))]
fn rename_unless_taken(_from: &Path, _to: &Path) -> std::io::Result<()> {
    Err(ErrorKind::Unsupported.into())
}

pub(crate) fn remove_unless_changed(
    paths: &[&Path],
    mut is_unchanged: impl FnMut(usize, &Path) -> bool,
) -> Result<Vec<bool>> {
    let mut set_asides = Vec::new();
    for path in paths {
        let moved = set_aside(path);
        match moved {
            Ok(moved) => set_asides.push(moved),
            Err(error) => {
                put_back_all(set_asides);
                return Err(error);
            }
        }
    }

    let moved: Vec<&SetAside> = set_asides.iter().collect();
    let removes = find_unchanged_and_left_alone(&moved, |index, set_aside| {
        is_unchanged(index, &set_aside.moved_to)
    });
    let mut first_error = None;
    for (set_aside, removes) in set_asides.into_iter().zip(&removes) {
        let resolved = if *removes {
            set_aside.delete()
        } else {
            set_aside.put_back()
        };
        if let Err(error) = resolved {
            first_error.get_or_insert(error);
        }
    }
    match first_error {
        Some(error) => Err(error),
        None => Ok(removes),
    }
}

fn put_back_all(set_asides: Vec<SetAside>) {
    for set_aside in set_asides {
        let put_back = set_aside.put_back();
        if let Err(error) = put_back {
            log::warn!("{error:#}");
        }
    }
}

fn follow_symlink(path: &Path) -> std::io::Result<Option<PathBuf>> {
    let is_symlink =
        std::fs::symlink_metadata(path).is_ok_and(|metadata| metadata.file_type().is_symlink());
    if !is_symlink {
        return Ok(None);
    }
    path.canonicalize().map(Some)
}

fn find_how_claude_code_writes(path: &Path) -> ClaudeCodeWrites {
    let is_prompt_history = path
        .file_name()
        .is_some_and(|name| name == PROMPT_HISTORY_FILE);
    if is_prompt_history {
        return ClaudeCodeWrites::AppendedLinesUnderItsLock;
    }
    let is_transcript = path
        .extension()
        .is_some_and(|extension| extension == TRANSCRIPT_EXTENSION);
    if is_transcript {
        return ClaudeCodeWrites::AppendedLines;
    }
    ClaudeCodeWrites::WholeFile
}

fn take_claude_codes_lock(path: &Path) -> Result<Option<Lock>> {
    let parent = find_parent(path);
    std::fs::create_dir_all(parent)
        .with_context(|| format!("Failed to create directory: {}", parent.display()))?;
    let locked_path = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let mut directory = locked_path.into_os_string();
    directory.push(CLAUDE_CODE_LOCK_SUFFIX);
    let directory = PathBuf::from(directory);

    let created = std::fs::create_dir(&directory);
    match created {
        Ok(()) => Ok(Some(Lock { directory })),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            remove_stale_lock(&directory);
            Ok(None)
        }
        Err(error) => Err(error).with_context(|| format!("Failed to lock {}", path.display())),
    }
}

fn remove_stale_lock(directory: &Path) {
    let last_refreshed = std::fs::metadata(directory).and_then(|metadata| metadata.modified());
    let is_stale = last_refreshed
        .ok()
        .and_then(|refreshed| refreshed.elapsed().ok())
        .is_some_and(|age| age > CLAUDE_CODE_LOCK_IS_STALE_AFTER);
    if !is_stale {
        return;
    }
    let removed = std::fs::remove_dir(directory);
    if let Err(error) = removed {
        log::debug!(
            "Failed to remove the stale {}: {error}",
            directory.display()
        );
    }
}

fn open_and_read(path: &Path) -> Result<Option<Held>> {
    let opened = File::open(path);
    let mut file = match opened {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to open {}", path.display()))
        }
    };
    let mut content = Vec::new();
    file.read_to_end(&mut content)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    Ok(Some(Held { file, content }))
}

fn write_over(
    path: &Path,
    claude_code_writes: ClaudeCodeWrites,
    held: Held,
    content: &[u8],
    on_step: &mut impl FnMut(Step),
) -> Result<bool> {
    let added_at_the_end = content
        .strip_prefix(held.content.as_slice())
        .filter(|_| claude_code_writes == ClaudeCodeWrites::AppendedLines);
    if let Some(added) = added_at_the_end {
        let opened_to_append = OpenOptions::new().read(true).append(true).open(path);
        if let Ok(mut file) = opened_to_append {
            return append_unless_changed(&mut file, path, &held.content, added);
        }
    }
    replace_unless_changed(path, claude_code_writes, held, content, on_step)
}

fn append_unless_changed(file: &mut File, path: &Path, held: &[u8], added: &[u8]) -> Result<bool> {
    let mut current = Vec::new();
    file.read_to_end(&mut current)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    if current != held {
        return Ok(false);
    }
    append(file, path, added)?;
    Ok(true)
}

fn append(file: &mut File, path: &Path, added: &[u8]) -> Result<()> {
    let mut written = 0;
    while written < added.len() {
        let attempted = file.write(&added[written..]);
        let wrote = match attempted {
            Ok(0) => Err(ErrorKind::WriteZero.into()),
            Err(error) if error.kind() == ErrorKind::Interrupted => Ok(0),
            other => other,
        };
        match wrote {
            Ok(count) => written += count,
            Err(error) => {
                let removed = remove_fragment(path, &added[..written]);
                if let Err(remove_error) = removed {
                    log::warn!(
                        "Failed to remove the half-written line at the end of {}: {remove_error}",
                        path.display()
                    );
                }
                return Err(error)
                    .with_context(|| format!("Failed to append to {}", path.display()));
            }
        }
    }
    Ok(())
}

fn remove_fragment(path: &Path, fragment: &[u8]) -> std::io::Result<()> {
    if fragment.is_empty() {
        return Ok(());
    }
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let len = file.metadata()?.len();
    let Some(fragment_start) = len.checked_sub(fragment.len() as u64) else {
        return Ok(());
    };
    file.seek(SeekFrom::Start(fragment_start))?;
    let mut end_of_file = Vec::new();
    file.read_to_end(&mut end_of_file)?;
    if end_of_file == fragment {
        file.set_len(fragment_start)?;
    }
    Ok(())
}

fn replace_unless_changed(
    path: &Path,
    claude_code_writes: ClaudeCodeWrites,
    held: Held,
    content: &[u8],
    on_step: &mut impl FnMut(Step),
) -> Result<bool> {
    let staged = stage(path, content)?.into_temp_path();
    let current = open_and_read(path)?.map(|current| current.content);
    if current.as_ref() != Some(&held.content) {
        return Ok(false);
    }

    on_step(Step::BeforeReplace);
    let may_be_appended_late = claude_code_writes == ClaudeCodeWrites::AppendedLines;
    drop(held.file);
    let replaced_copy = name_left_behind(path, LeftBehind::ReplacedCopy);
    let swapped = swap(&staged, path, &replaced_copy);
    match swapped {
        Ok(()) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            resolve_left_behind(&replaced_copy, path, LeftBehind::ReplacedCopy)?;
            return Ok(false);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to replace {}", path.display()))
        }
    }

    on_step(Step::AfterReplace);
    let writers_closed = are_writers_closed(&replaced_copy);
    if !writers_closed {
        put_back(&replaced_copy, path, content, claude_code_writes)?;
        return Ok(false);
    }
    let replaced_content = std::fs::read(&replaced_copy)
        .with_context(|| format!("Failed to read the replaced {}", path.display()))?;
    let appended_late = replaced_content
        .strip_prefix(held.content.as_slice())
        .filter(|appended_late| may_be_appended_late || appended_late.is_empty());
    let Some(appended_late) = appended_late else {
        put_back(&replaced_copy, path, content, claude_code_writes)?;
        return Ok(false);
    };
    carry_over(path, appended_late)?;
    std::fs::remove_file(&replaced_copy)
        .with_context(|| format!("Failed to delete {}", replaced_copy.display()))?;
    Ok(true)
}

fn put_back(
    other_version: &Path,
    path: &Path,
    placed: &[u8],
    claude_code_writes: ClaudeCodeWrites,
) -> Result<()> {
    let describe_kept_copy = || {
        format!(
            "{} changed while it was being replaced; one of its versions is kept as {}",
            path.display(),
            other_version.display()
        )
    };
    exchange(other_version, path).with_context(describe_kept_copy)?;
    let writers_closed = are_writers_closed(other_version);
    let came_back = std::fs::read(other_version).with_context(describe_kept_copy)?;
    let may_be_appended = claude_code_writes != ClaudeCodeWrites::WholeFile;
    let written_since = came_back
        .strip_prefix(placed)
        .filter(|written_since| may_be_appended || written_since.is_empty())
        .filter(|_| writers_closed);
    let Some(written_since) = written_since else {
        exchange(other_version, path).with_context(describe_kept_copy)?;
        return keep_under_unique_name(other_version, path);
    };
    carry_over(path, written_since).with_context(describe_kept_copy)?;
    std::fs::remove_file(other_version)
        .with_context(|| format!("Failed to delete {}", other_version.display()))
}

fn are_writers_closed(path: &Path) -> bool {
    let writers = wait_for_writers_to_close(vec![path.to_path_buf()]);
    writers.still_open.is_empty()
}

fn wait_for_writers_to_close(paths: Vec<PathBuf>) -> Writers {
    let mut were_open = HashSet::new();
    let mut watched = paths;
    for _ in 0..MAX_ATTEMPTS {
        let open = find_open_for_writing_elsewhere(&watched);
        if open.is_empty() {
            return Writers {
                were_open,
                still_open: open,
            };
        }
        were_open.extend(open.iter().cloned());
        watched = open.into_iter().collect();
        std::thread::sleep(WAIT_FOR_LATE_WRITERS);
    }
    Writers {
        were_open,
        still_open: watched.into_iter().collect(),
    }
}

#[cfg(target_os = "linux")]
fn find_open_for_writing_elsewhere(paths: &[PathBuf]) -> HashSet<PathBuf> {
    let mut open = HashSet::new();
    let by_target: std::collections::HashMap<PathBuf, &PathBuf> = paths
        .iter()
        .filter_map(|path| Some((path.canonicalize().ok()?, path)))
        .collect();
    if by_target.is_empty() {
        return open;
    }
    let Ok(processes) = std::fs::read_dir(PROCESS_TABLE) else {
        return open;
    };
    let own_process_id = std::process::id();
    let other_processes = processes.flatten().filter(|process| {
        let process_id = process
            .file_name()
            .to_str()
            .and_then(|name| name.parse().ok());
        process_id.is_some_and(|process_id: u32| process_id != own_process_id)
    });
    for process in other_processes {
        collect_opened_for_writing(&process.path(), &by_target, &mut open);
    }
    open
}

#[cfg(target_os = "linux")]
fn collect_opened_for_writing(
    process: &Path,
    by_target: &std::collections::HashMap<PathBuf, &PathBuf>,
    open: &mut HashSet<PathBuf>,
) {
    let Ok(descriptors) = std::fs::read_dir(process.join("fd")) else {
        return;
    };
    for descriptor in descriptors.flatten() {
        let Ok(opened) = std::fs::read_link(descriptor.path()) else {
            continue;
        };
        let Some(path) = by_target.get(&opened) else {
            continue;
        };
        let descriptor_info = process.join("fdinfo").join(descriptor.file_name());
        if is_opened_for_writing(&descriptor_info) {
            open.insert(PathBuf::clone(path));
        }
    }
}

#[cfg(target_os = "linux")]
fn is_opened_for_writing(descriptor_info: &Path) -> bool {
    let read = std::fs::read_to_string(descriptor_info);
    let info = match read {
        Ok(info) => info,
        Err(error) => return error.kind() != ErrorKind::NotFound,
    };
    let flags = info
        .lines()
        .find_map(|line| line.strip_prefix(DESCRIPTOR_FLAGS_FIELD))
        .and_then(|flags| u32::from_str_radix(flags.trim(), 8).ok());
    flags.is_none_or(|flags| flags & OPEN_ACCESS_MODE != OPENED_READ_ONLY)
}

// @invariant No portable way to see another process's open files here: a write through a handle
// opened before the swap and landing after the 10 ms wait still goes to the replaced copy.
#[cfg(not(target_os = "linux"))]
fn find_open_for_writing_elsewhere(_paths: &[PathBuf]) -> HashSet<PathBuf> {
    HashSet::new()
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn swap(staged: &Path, path: &Path, replaced_copy: &Path) -> std::io::Result<()> {
    move_unless_taken(staged, replaced_copy)?;
    let exchanged = exchange(replaced_copy, path);
    if exchanged.is_err() {
        std::fs::rename(replaced_copy, staged)?;
    }
    exchanged
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn exchange(first: &Path, second: &Path) -> std::io::Result<()> {
    use rustix::fs::{renameat_with, RenameFlags, CWD};

    #[cfg(test)]
    if tests::lacks_exchange(second) {
        return Err(refuse_if_unsupported(
            ErrorKind::InvalidInput.into(),
            second,
            ATOMIC_SWAPS,
        ));
    }
    let exchanged = renameat_with(CWD, first, CWD, second, RenameFlags::EXCHANGE);
    exchanged.map_err(|error| refuse_if_unsupported(error.into(), second, ATOMIC_SWAPS))
}

#[cfg(windows)]
fn swap(staged: &Path, path: &Path, replaced_copy: &Path) -> std::io::Result<()> {
    let is_taken = std::fs::symlink_metadata(replaced_copy).is_ok();
    if is_taken {
        return Err(ErrorKind::AlreadyExists.into());
    }
    replace_keeping_backup(path, staged, replaced_copy)
}

// @invariant Between the two calls the version swapped out sits as `.replaced`, a name the next
// run does not look for; only a put-back after a changed replaced copy goes through here.
#[cfg(windows)]
fn exchange(replacement: &Path, path: &Path) -> std::io::Result<()> {
    #[cfg(test)]
    if tests::lacks_exchange(path) {
        return Err(refuse_if_unsupported(
            ErrorKind::InvalidInput.into(),
            path,
            ATOMIC_SWAPS,
        ));
    }
    let mut displaced = replacement.as_os_str().to_os_string();
    displaced.push(DISPLACED_SUFFIX);
    let displaced = PathBuf::from(displaced);
    replace_keeping_backup(path, replacement, &displaced)?;
    std::fs::rename(&displaced, replacement)
}

#[cfg(windows)]
fn replace_keeping_backup(
    path: &Path,
    replacement: &Path,
    displaced: &Path,
) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

    let to_wide = |path: &Path| -> Vec<u16> {
        path.as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    };
    let replaced_name = to_wide(path);
    let replacement_name = to_wide(replacement);
    let backup_name = to_wide(displaced);
    let no_flags = 0;
    let replaced = unsafe {
        ReplaceFileW(
            replaced_name.as_ptr(),
            replacement_name.as_ptr(),
            backup_name.as_ptr(),
            no_flags,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if replaced == 0 {
        let error = refuse_if_unsupported(std::io::Error::last_os_error(), path, ATOMIC_SWAPS);
        let replaced_was_moved_aside = displaced.exists();
        if replaced_was_moved_aside {
            let moved_aside = SetAside {
                path: path.to_path_buf(),
                moved_to: displaced.to_path_buf(),
            };
            moved_aside.put_back().map_err(std::io::Error::other)?;
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    windows
)))]
fn swap(_staged: &Path, path: &Path, _replaced_copy: &Path) -> std::io::Result<()> {
    Err(refuse_filesystem(find_parent(path), ATOMIC_SWAPS))
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    windows
)))]
fn exchange(_first: &Path, second: &Path) -> std::io::Result<()> {
    Err(refuse_filesystem(find_parent(second), ATOMIC_SWAPS))
}

fn carry_over(path: &Path, appended_late: &[u8]) -> Result<()> {
    if appended_late.is_empty() {
        return Ok(());
    }
    let mut file = OpenOptions::new()
        .append(true)
        .open(path)
        .with_context(|| format!("Failed to open {}", path.display()))?;
    append(&mut file, path, appended_late)
}

fn create_unless_present(path: &Path, content: &[u8]) -> Result<bool> {
    let mut staged = stage(path, content)?.into_temp_path();
    let created = move_unless_taken(&staged, path);
    match created {
        Ok(()) => {
            staged.disable_cleanup(true);
            Ok(true)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => Err(error).with_context(|| format!("Failed to create {}", path.display())),
    }
}

fn find_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn stage(path: &Path, content: &[u8]) -> Result<NamedTempFile> {
    let parent = find_parent(path);
    std::fs::create_dir_all(parent)
        .with_context(|| format!("Failed to create directory: {}", parent.display()))?;
    let mut staged = NamedTempFile::new_in(parent)
        .with_context(|| format!("Failed to create a temp file in {}", parent.display()))?;
    staged
        .write_all(content)
        .with_context(|| format!("Failed to write a temp file for {}", path.display()))?;
    if let Ok(existing) = std::fs::metadata(path) {
        std::fs::set_permissions(staged.path(), existing.permissions())?;
    }
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    pub(super) const FILESYSTEM_WITHOUT_EXCHANGE: u64 = u64::MAX;

    thread_local! {
        static LACKS_EXCHANGE: std::cell::RefCell<Option<PathBuf>> =
            const { std::cell::RefCell::new(None) };
    }

    pub(super) fn lacks_exchange(path: &Path) -> bool {
        LACKS_EXCHANGE.with_borrow(|folder| {
            folder
                .as_ref()
                .is_some_and(|folder| path.starts_with(folder))
        })
    }

    fn try_the_next_locked_run_lacking_exchange_in(
        claude_dir: &Path,
        folder_without_exchange: &Path,
    ) -> Result<()> {
        let folder_without_exchange = folder_without_exchange.canonicalize().unwrap();
        LACKS_EXCHANGE.set(Some(folder_without_exchange));
        let refused = try_the_next_locked_run(claude_dir);
        LACKS_EXCHANGE.set(None);
        refused
    }

    fn drop_first_line(content: Option<&[u8]>) -> Result<Edit> {
        let content = content.unwrap_or_default();
        let first_line_end = content.iter().position(|byte| *byte == b'\n');
        let rest = first_line_end.map_or(content, |end| &content[end + 1..]);
        Ok(Edit::Replace(rest.to_vec()))
    }

    #[test]
    fn a_line_appended_to_the_replaced_file_after_the_rename_is_carried_over() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.jsonl");
        std::fs::write(&path, "pulled\nheld\n").unwrap();
        let mut opened_before_the_rename = OpenOptions::new().append(true).open(&path).unwrap();

        let outcome = rewrite_with(&path, drop_first_line, |step| {
            if step == Step::AfterReplace {
                opened_before_the_rename.write_all(b"live\n").unwrap();
            }
        })
        .unwrap();

        assert_eq!(outcome, Outcome::Written);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "held\nlive\n");
    }

    fn save_like_claude_code(path: &Path, content: &str) {
        let staged = path.with_extension("tmp-claude-code");
        std::fs::write(&staged, content).unwrap();
        std::fs::rename(&staged, path).unwrap();
    }

    #[test]
    fn an_edit_saved_between_the_last_read_and_the_rename_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("MEMORY.md");
        std::fs::write(&path, "- [A](a.md) a\n").unwrap();
        let mut saved = false;

        let outcome = rewrite_with(&path, add_pulled_entry, |step| {
            if step == Step::BeforeReplace && !saved {
                saved = true;
                save_like_claude_code(&path, "- [A](a.md) a\n- [E](e.md) edited\n");
            }
        })
        .unwrap();

        assert_eq!(outcome, Outcome::Written);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "- [A](a.md) a\n- [E](e.md) edited\n- [P](p.md) pulled\n"
        );
    }

    #[cfg(target_os = "linux")]
    fn start_writer(opened: File) -> std::process::Child {
        std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .stdout(opened)
            .spawn()
            .unwrap()
    }

    #[cfg(target_os = "linux")]
    fn write_through(mut writer: std::process::Child, content: &[u8]) {
        let mut input = writer.stdin.take().unwrap();
        input.write_all(content).unwrap();
        drop(input);
        writer.wait().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_line_written_late_through_a_handle_opened_before_the_rename_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.jsonl");
        std::fs::write(&path, "pulled\nheld\n").unwrap();
        let opened_before_the_rename = OpenOptions::new().append(true).open(&path).unwrap();
        let session = start_writer(opened_before_the_rename);

        let outcome = rewrite_with(&path, drop_first_line, |_| {}).unwrap();
        write_through(session, b"live\n");

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "pulled\nheld\nlive\n"
        );
        assert_eq!(outcome, Outcome::KeptChanging);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_line_written_through_a_handle_opened_before_the_set_aside_is_kept() {
        let claude_dir = tempfile::tempdir().unwrap();
        let transcript = write_transcript(claude_dir.path());
        let opened_before_the_set_aside =
            OpenOptions::new().append(true).open(&transcript).unwrap();
        let session = start_writer(opened_before_the_set_aside);

        let removed = remove_unless_changed(&[&transcript], |_, _| true).unwrap();
        write_through(session, b"{\"uuid\":\"late\"}\n");

        assert_eq!(removed, [false]);
        assert_eq!(
            std::fs::read_to_string(&transcript).unwrap(),
            "{\"uuid\":\"held\"}\n{\"uuid\":\"late\"}\n"
        );
    }

    fn add_pulled_entry(content: Option<&[u8]>) -> Result<Edit> {
        let mut merged = content.unwrap_or_default().to_vec();
        merged.extend_from_slice(b"- [P](p.md) pulled\n");
        Ok(Edit::Replace(merged))
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_save_that_truncated_the_file_before_the_swap_and_writes_after_it_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("MEMORY.md");
        std::fs::write(&path, "- [A](a.md) a\n").unwrap();
        let mut saving = None;

        let outcome = rewrite_with(&path, add_pulled_entry, |step| {
            if step == Step::BeforeReplace && saving.is_none() {
                let truncated = File::create(&path).unwrap();
                saving = Some(start_writer(truncated));
            }
        })
        .unwrap();
        write_through(saving.unwrap(), b"- [A](a.md) a\n- [E](e.md) edited\n");

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "- [A](a.md) a\n- [E](e.md) edited\n"
        );
        assert_eq!(outcome, Outcome::KeptChanging);
    }

    #[test]
    fn the_newest_of_two_saves_during_a_rewrite_stays_live_and_the_other_is_kept_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("MEMORY.md");
        std::fs::write(&path, "- [A](a.md) a\n").unwrap();
        let first_save = "- [A](a.md) a\n- [F](f.md) first\n";
        let second_save = "- [A](a.md) a\n- [S](s.md) second\n";
        let mut saves = 0;

        let outcome = rewrite_with(&path, add_pulled_entry, |step| {
            let save = match (step, saves) {
                (Step::BeforeReplace, 0) => first_save,
                (Step::AfterReplace, 1) => second_save,
                _ => return,
            };
            save_like_claude_code(&path, save);
            saves += 1;
        })
        .unwrap();

        assert_eq!(outcome, Outcome::Written);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{second_save}- [P](p.md) pulled\n")
        );
        let names = list_folder(dir.path());
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names[1].starts_with("MEMORY.md.sync-kept-"), "{names:?}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(&names[1])).unwrap(),
            first_save
        );
    }

    #[test]
    fn prompt_history_is_rewritten_only_under_claude_codes_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROMPT_HISTORY_FILE);
        std::fs::write(&path, "pulled\nheld\n").unwrap();
        let claude_codes_lock = dir
            .path()
            .canonicalize()
            .unwrap()
            .join("history.jsonl.lock");

        std::fs::create_dir(&claude_codes_lock).unwrap();
        let while_locked = rewrite(&path, drop_first_line).unwrap();
        assert_eq!(while_locked, Outcome::KeptChanging);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "pulled\nheld\n");

        std::fs::remove_dir(&claude_codes_lock).unwrap();
        let mut was_locked_during_the_write = false;
        let once_free = rewrite_with(&path, drop_first_line, |_| {
            was_locked_during_the_write = claude_codes_lock.is_dir();
        })
        .unwrap();
        assert_eq!(once_free, Outcome::Written);
        assert!(was_locked_during_the_write);
        assert!(!claude_codes_lock.exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "held\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_lock_left_behind_is_taken_over_once_it_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(PROMPT_HISTORY_FILE);
        std::fs::write(&path, "pulled\nheld\n").unwrap();
        let left_behind = dir
            .path()
            .canonicalize()
            .unwrap()
            .join("history.jsonl.lock");
        std::fs::create_dir(&left_behind).unwrap();
        let last_refreshed = std::time::SystemTime::now() - CLAUDE_CODE_LOCK_IS_STALE_AFTER * 2;
        File::open(&left_behind)
            .unwrap()
            .set_modified(last_refreshed)
            .unwrap();

        let outcome = rewrite(&path, drop_first_line).unwrap();

        assert_eq!(outcome, Outcome::Written);
        assert!(!left_behind.exists());
    }

    #[test]
    #[serial_test::serial]
    fn a_delete_killed_after_the_file_was_set_aside_is_put_back_by_the_next_run() {
        let claude_dir = tempfile::tempdir().unwrap();
        let agent = claude_dir.path().join("agents").join("reviewer.md");
        std::fs::create_dir_all(agent.parent().unwrap()).unwrap();
        std::fs::write(&agent, "kept\n").unwrap();

        let killed = std::panic::catch_unwind(|| {
            remove_unless_changed(&[&agent], |_, _| panic!("killed during the final check"))
        });
        assert!(killed.is_err());
        assert!(!agent.exists(), "the kill left the file at its own name");

        run_the_next_locked_run(claude_dir.path());

        assert_eq!(list_folder(agent.parent().unwrap()), ["reviewer.md"]);
        assert_eq!(std::fs::read_to_string(&agent).unwrap(), "kept\n");
    }

    fn run_the_next_locked_run(claude_dir: &Path) {
        try_the_next_locked_run(claude_dir).unwrap();
    }

    fn try_the_next_locked_run(claude_dir: &Path) -> Result<()> {
        let config_dir = tempfile::tempdir().unwrap();
        let previous_claude_dir = std::env::var_os("CLAUDE_CODE_SYNC_CLAUDE_DIR");
        let previous_config_dir = std::env::var_os("CLAUDE_CODE_SYNC_CONFIG_DIR");
        std::env::set_var("CLAUDE_CODE_SYNC_CLAUDE_DIR", claude_dir);
        std::env::set_var("CLAUDE_CODE_SYNC_CONFIG_DIR", config_dir.path());
        let locked = crate::run_lock::lock_this_run();
        for (name, previous) in [
            ("CLAUDE_CODE_SYNC_CLAUDE_DIR", previous_claude_dir),
            ("CLAUDE_CODE_SYNC_CONFIG_DIR", previous_config_dir),
        ] {
            match previous {
                Some(value) => std::env::set_var(name, value),
                None => std::env::remove_var(name),
            }
        }
        locked
    }

    fn list_folder(folder: &Path) -> Vec<String> {
        let mut names: Vec<_> = std::fs::read_dir(folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    fn write_transcript(claude_dir: &Path) -> PathBuf {
        let transcript = claude_dir.join("projects").join("-tmp-p").join("s.jsonl");
        std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        std::fs::write(&transcript, "{\"uuid\":\"held\"}\n").unwrap();
        transcript
    }

    fn kill_between_the_swap_and_the_cleanup(transcript: &Path, late_line: &[u8]) {
        let mut opened_before_the_swap = OpenOptions::new().append(true).open(transcript).unwrap();
        let insert_pulled_line = |content: Option<&[u8]>| {
            let mut merged = b"{\"uuid\":\"pulled\"}\n".to_vec();
            merged.extend_from_slice(content.unwrap_or_default());
            Ok(Edit::Replace(merged))
        };
        let killed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            rewrite_with(transcript, insert_pulled_line, |step| {
                if step == Step::AfterReplace {
                    opened_before_the_swap.write_all(late_line).unwrap();
                    panic!("killed between the swap and the cleanup");
                }
            })
        }));
        assert!(killed.is_err());
    }

    #[test]
    #[serial_test::serial]
    fn a_line_appended_late_to_a_rewrite_killed_after_the_swap_is_kept_without_blocking_the_next_rewrite(
    ) {
        let claude_dir = tempfile::tempdir().unwrap();
        let transcript = write_transcript(claude_dir.path());

        kill_between_the_swap_and_the_cleanup(&transcript, b"{\"uuid\":\"late\"}\n");
        run_the_next_locked_run(claude_dir.path());
        let next_rewrite = rewrite(&transcript, drop_first_line).unwrap();

        assert_eq!(next_rewrite, Outcome::Written);
        assert_eq!(
            std::fs::read_to_string(&transcript).unwrap(),
            "{\"uuid\":\"held\"}\n"
        );
        let names = list_folder(transcript.parent().unwrap());
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names[1].starts_with("s.jsonl.sync-kept-"), "{names:?}");
        assert_eq!(
            std::fs::read_to_string(transcript.with_file_name(&names[1])).unwrap(),
            "{\"uuid\":\"held\"}\n{\"uuid\":\"late\"}\n"
        );
    }

    fn append_by_path(path: &Path, line: &[u8]) {
        let mut created_again = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        created_again.write_all(line).unwrap();
    }

    #[test]
    fn a_line_appended_while_the_transcript_is_set_aside_joins_its_history() {
        let claude_dir = tempfile::tempdir().unwrap();
        let transcript = write_transcript(claude_dir.path());

        let removed = remove_unless_changed(&[&transcript], |_, _| {
            append_by_path(&transcript, b"{\"uuid\":\"late\"}\n");
            true
        })
        .unwrap();

        assert_eq!(removed, [false]);
        assert_eq!(list_folder(transcript.parent().unwrap()), ["s.jsonl"]);
        assert_eq!(
            std::fs::read_to_string(&transcript).unwrap(),
            "{\"uuid\":\"held\"}\n{\"uuid\":\"late\"}\n"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_line_appended_while_a_killed_run_had_the_transcript_set_aside_joins_its_history() {
        let claude_dir = tempfile::tempdir().unwrap();
        let transcript = write_transcript(claude_dir.path());

        let killed = std::panic::catch_unwind(|| {
            remove_unless_changed(&[&transcript], |_, _| {
                append_by_path(&transcript, b"{\"uuid\":\"late\"}\n");
                panic!("killed during the final check")
            })
        });
        assert!(killed.is_err());
        run_the_next_locked_run(claude_dir.path());

        assert_eq!(list_folder(transcript.parent().unwrap()), ["s.jsonl"]);
        assert_eq!(
            std::fs::read_to_string(&transcript).unwrap(),
            "{\"uuid\":\"held\"}\n{\"uuid\":\"late\"}\n"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_rewrite_killed_after_the_swap_leaves_nothing_once_the_file_holds_the_replaced_copy() {
        let claude_dir = tempfile::tempdir().unwrap();
        let transcript = write_transcript(claude_dir.path());

        kill_between_the_swap_and_the_cleanup(&transcript, b"");
        run_the_next_locked_run(claude_dir.path());

        assert_eq!(list_folder(transcript.parent().unwrap()), ["s.jsonl"]);
        assert_eq!(
            std::fs::read_to_string(&transcript).unwrap(),
            "{\"uuid\":\"pulled\"}\n{\"uuid\":\"held\"}\n"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_set_aside_copy_the_live_transcript_already_holds_is_deleted_not_joined() {
        let claude_dir = tempfile::tempdir().unwrap();
        let linked = write_transcript(claude_dir.path());
        let copied = linked.with_file_name("t.jsonl");
        std::fs::copy(&linked, &copied).unwrap();
        std::fs::hard_link(&linked, name_left_behind(&linked, LeftBehind::SetAside)).unwrap();
        std::fs::copy(&copied, name_left_behind(&copied, LeftBehind::SetAside)).unwrap();

        run_the_next_locked_run(claude_dir.path());

        assert_eq!(
            list_folder(linked.parent().unwrap()),
            ["s.jsonl", "t.jsonl"]
        );
        for transcript in [&linked, &copied] {
            assert_eq!(
                std::fs::read_to_string(transcript).unwrap(),
                "{\"uuid\":\"held\"}\n"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn a_set_aside_line_that_differs_from_the_live_line_with_its_uuid_joins_the_history() {
        let claude_dir = tempfile::tempdir().unwrap();
        let transcript = write_transcript(claude_dir.path());
        std::fs::write(&transcript, "{\"uuid\":\"held\",\"v\":2}\n").unwrap();
        std::fs::write(
            name_left_behind(&transcript, LeftBehind::SetAside),
            "{\"uuid\":\"held\",\"v\":1}\n",
        )
        .unwrap();

        run_the_next_locked_run(claude_dir.path());

        assert_eq!(list_folder(transcript.parent().unwrap()), ["s.jsonl"]);
        assert_eq!(
            std::fs::read_to_string(&transcript).unwrap(),
            "{\"uuid\":\"held\",\"v\":1}\n{\"uuid\":\"held\",\"v\":2}\n"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_set_aside_whole_file_stays_beside_the_version_saved_since() {
        let claude_dir = tempfile::tempdir().unwrap();
        let agent = claude_dir.path().join("agents").join("reviewer.md");
        std::fs::create_dir_all(agent.parent().unwrap()).unwrap();
        std::fs::write(name_left_behind(&agent, LeftBehind::SetAside), "stale\n").unwrap();
        std::fs::write(&agent, "").unwrap();

        run_the_next_locked_run(claude_dir.path());

        assert_eq!(std::fs::read_to_string(&agent).unwrap(), "");
        let names = list_folder(agent.parent().unwrap());
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names[1].starts_with("reviewer.md.sync-kept-"), "{names:?}");
        assert_eq!(
            std::fs::read_to_string(agent.with_file_name(&names[1])).unwrap(),
            "stale\n"
        );
    }

    #[test]
    #[serial_test::serial]
    fn a_run_on_a_filesystem_without_atomic_swaps_is_refused_before_it_changes_anything() {
        let claude_dir = tempfile::tempdir().unwrap();
        let transcript = write_transcript(claude_dir.path());
        let set_aside = name_left_behind(&transcript, LeftBehind::SetAside);
        std::fs::rename(&transcript, &set_aside).unwrap();

        let refused =
            try_the_next_locked_run_lacking_exchange_in(claude_dir.path(), claude_dir.path());

        assert_refused_for(refused, claude_dir.path());
        assert_eq!(list_folder(claude_dir.path()), ["projects"]);
        assert_eq!(
            list_folder(transcript.parent().unwrap()),
            ["s.jsonl.sync-aside"]
        );
    }

    #[test]
    #[cfg(unix)]
    #[serial_test::serial]
    fn a_symlinked_folder_on_a_filesystem_without_atomic_swaps_is_refused_before_it_changes_anything(
    ) {
        let claude_dir = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let transcript = write_transcript(elsewhere.path());
        let set_aside = name_left_behind(&transcript, LeftBehind::SetAside);
        std::fs::rename(&transcript, &set_aside).unwrap();
        let linked_projects = elsewhere.path().join("projects");
        std::os::unix::fs::symlink(&linked_projects, claude_dir.path().join("projects")).unwrap();

        let refused =
            try_the_next_locked_run_lacking_exchange_in(claude_dir.path(), &linked_projects);

        assert_refused_for(refused, &linked_projects);
        assert_eq!(list_folder(claude_dir.path()), ["projects"]);
        assert_eq!(list_folder(&linked_projects), ["-tmp-p"]);
        assert_eq!(
            list_folder(transcript.parent().unwrap()),
            ["s.jsonl.sync-aside"]
        );
    }

    fn assert_refused_for(refused: Result<()>, folder: &Path) {
        let refusal = format!("{:#}", refused.unwrap_err());
        let expected = format!(
            "{} is on a filesystem without atomic file swaps",
            folder.canonicalize().unwrap().display()
        );
        assert!(refusal.starts_with(&expected), "{refusal}");
    }

    #[test]
    fn a_replaced_copy_left_by_an_earlier_run_is_kept_aside_and_the_rewrite_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("MEMORY.md");
        std::fs::write(&path, "- [A](a.md) a\n").unwrap();
        std::fs::write(name_left_behind(&path, LeftBehind::ReplacedCopy), "stale\n").unwrap();

        let outcome = rewrite(&path, add_pulled_entry).unwrap();

        assert_eq!(outcome, Outcome::Written);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "- [A](a.md) a\n- [P](p.md) pulled\n"
        );
        let names = list_folder(dir.path());
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(names[1].starts_with("MEMORY.md.sync-kept-"), "{names:?}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join(&names[1])).unwrap(),
            "stale\n"
        );
    }

    #[test]
    fn the_fragment_of_a_failed_append_goes_only_while_it_ends_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("live.jsonl");

        std::fs::write(&path, "held\n{\"uuid\":\"rem").unwrap();
        remove_fragment(&path, b"{\"uuid\":\"rem").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "held\n");

        let appended_after = "held\n{\"uuid\":\"rem{\"uuid\":\"live\"}\n";
        std::fs::write(&path, appended_after).unwrap();
        remove_fragment(&path, b"{\"uuid\":\"rem").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), appended_after);
    }
}
