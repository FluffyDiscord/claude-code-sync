use anyhow::{Context, Result};
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use tempfile::NamedTempFile;

pub(crate) const MAX_ATTEMPTS: usize = 5;
const WAIT_FOR_LATE_WRITERS: std::time::Duration = std::time::Duration::from_millis(10);
const WAIT_FOR_LOCK: std::time::Duration = std::time::Duration::from_millis(50);
const CLAUDE_CODE_LOCK_IS_STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(10);
const PROMPT_HISTORY_FILE: &str = "history.jsonl";
const TRANSCRIPT_EXTENSION: &str = "jsonl";
const CLAUDE_CODE_LOCK_SUFFIX: &str = ".lock";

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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    BeforeWrite,
    AfterReplace,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClaudeCodeWrites {
    AppendedLines,
    AppendedLinesUnderItsLock,
    WholeFile,
}

struct Held {
    file: File,
    content: Vec<u8>,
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
        let describe_kept_copy = || {
            format!(
                "{} could not be put back; it is kept as {}",
                self.path.display(),
                self.moved_to.display()
            )
        };
        let mut moved =
            tempfile::TempPath::try_from_path(&self.moved_to).with_context(describe_kept_copy)?;
        moved.disable_cleanup(true);
        let put_back = moved.persist_noclobber(&self.path);
        put_back
            .map_err(|error| error.error)
            .with_context(describe_kept_copy)
    }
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
    let parent = find_parent(path);
    let moved_to = NamedTempFile::new_in(parent)
        .with_context(|| format!("Failed to create a temp file in {}", parent.display()))?
        .into_temp_path()
        .keep()?;
    let moved = std::fs::rename(path, &moved_to);
    if let Err(error) = moved {
        let _ = std::fs::remove_file(&moved_to);
        return Err(error).with_context(|| format!("Failed to move {} aside", path.display()));
    }
    Ok(SetAside {
        path: path.to_path_buf(),
        moved_to,
    })
}

pub(crate) fn remove_unless_changed(
    path: &Path,
    is_unchanged: impl FnOnce(&Path) -> bool,
) -> Result<bool> {
    let set_aside = set_aside(path)?;
    let is_unchanged = is_unchanged(&set_aside.moved_to);
    if is_unchanged {
        set_aside.delete()?;
    } else {
        set_aside.put_back()?;
    }
    Ok(is_unchanged)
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
    let staged = stage(path, content)?;
    let current = open_and_read(path)?.map(|current| current.content);
    if current.as_ref() != Some(&held.content) {
        return Ok(false);
    }

    let replaced = keep_open_across_the_rename(held.file);
    staged
        .persist(path)
        .with_context(|| format!("Failed to replace {}", path.display()))?;

    let may_be_appended_late = claude_code_writes == ClaudeCodeWrites::AppendedLines;
    let Some(mut replaced) = replaced.filter(|_| may_be_appended_late) else {
        return Ok(true);
    };
    on_step(Step::AfterReplace);
    let appended_late = read_appended_late(&mut replaced, &held.content)
        .with_context(|| format!("Failed to re-read the replaced {}", path.display()))?;
    carry_over(path, &appended_late)?;
    Ok(true)
}

#[cfg(unix)]
fn keep_open_across_the_rename(file: File) -> Option<File> {
    Some(file)
}

// @invariant Windows refuses to rename over a file this process still has open.
#[cfg(not(unix))]
fn keep_open_across_the_rename(_file: File) -> Option<File> {
    None
}

fn read_appended_late(replaced: &mut File, held: &[u8]) -> std::io::Result<Vec<u8>> {
    replaced.seek(SeekFrom::Start(0))?;
    let mut content = Vec::new();
    replaced.read_to_end(&mut content)?;
    let appended_late = content.strip_prefix(held).unwrap_or_default();
    Ok(appended_late.to_vec())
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
    let staged = stage(path, content)?;
    let created = staged.persist_noclobber(path);
    match created {
        Ok(_) => Ok(true),
        Err(error) if error.error.kind() == ErrorKind::AlreadyExists => Ok(false),
        Err(error) => {
            Err(error.error).with_context(|| format!("Failed to create {}", path.display()))
        }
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

    fn drop_first_line(content: Option<&[u8]>) -> Result<Edit> {
        let content = content.unwrap_or_default();
        let first_line_end = content.iter().position(|byte| *byte == b'\n');
        let rest = first_line_end.map_or(content, |end| &content[end + 1..]);
        Ok(Edit::Replace(rest.to_vec()))
    }

    #[cfg(unix)]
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
