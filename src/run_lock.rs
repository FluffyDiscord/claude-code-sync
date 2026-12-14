use anyhow::{bail, Context, Result};
use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::artifacts::registry::{SourceSpec, REGISTRY};
use crate::config::ConfigManager;

static HELD_RUN_LOCK: OnceLock<File> = OnceLock::new();

const TOP_LEVEL_ONLY: usize = 1;
const WHOLE_TREE: usize = usize::MAX;
const GIT_DIRECTORY: &str = ".git";
const GITFILE_PREFIX: &str = "gitdir: ";

pub fn lock_this_run() -> Result<()> {
    ConfigManager::ensure_config_dir()?;
    let lock_path = ConfigManager::run_lock_path()?;
    let lock_file = open_lock_file(&lock_path)?;

    match lock_file.try_lock() {
        Ok(()) => {
            HELD_RUN_LOCK.set(lock_file).ok();
        }
        Err(TryLockError::WouldBlock) => bail!(
            "Another claude-code-sync run is in progress on this machine. \
             Wait for it to finish, then run this command again."
        ),
        Err(TryLockError::Error(error)) => {
            let filesystem_cannot_lock = is_locking_unsupported(&error);
            if !filesystem_cannot_lock {
                return Err(error)
                    .with_context(|| format!("Failed to lock {}", lock_path.display()));
            }
            log::warn!(
                "The filesystem of {} can't lock files, so this run doesn't stop \
                 another claude-code-sync run from starting at the same time.",
                lock_path.display()
            );
        }
    }
    check_filesystems()?;
    crate::logger::rotate_log_of_locked_run();
    put_back_files_set_aside_by_earlier_runs();
    Ok(())
}

fn check_filesystems() -> Result<()> {
    let directories = list_directories_to_check()?;
    crate::live_file::check_filesystems(directories)
}

fn list_directories_to_check() -> Result<Vec<PathBuf>> {
    let claude_dir = crate::sync::discovery::claude_home_dir()?;
    let mut directories = vec![claude_dir.clone(), ConfigManager::config_dir()?];
    let set_aside_folders = list_folders_that_can_hold_files_set_aside();
    directories.extend(set_aside_folders.into_iter().map(|(folder, _)| folder));
    directories.extend(list_folders_of_link_targets(&claude_dir));
    let sync_state = crate::sync::SyncState::load();
    if let Ok(sync_state) = sync_state {
        let unseen_by_git = find_folder_unseen_by_git(&sync_state.sync_repo_path);
        directories.extend(unseen_by_git);
    }
    Ok(directories)
}

fn list_folders_of_link_targets(claude_dir: &Path) -> Vec<PathBuf> {
    REGISTRY
        .iter()
        .filter_map(|category| match category.source {
            SourceSpec::Files(files) => Some(files),
            SourceSpec::Dir(_) => None,
        })
        .flatten()
        .filter_map(|file| claude_dir.join(file).canonicalize().ok())
        .filter_map(|target| Some(target.parent()?.to_path_buf()))
        .collect()
}

fn find_folder_unseen_by_git(repo: &Path) -> Option<PathBuf> {
    let git_path = repo.join(GIT_DIRECTORY);
    let is_git_directory = git_path.is_dir();
    if is_git_directory {
        return Some(git_path);
    }
    let gitfile = std::fs::read_to_string(&git_path);
    match gitfile {
        Ok(gitfile) => {
            let git_directory = gitfile.strip_prefix(GITFILE_PREFIX)?.trim_end();
            Some(repo.join(git_directory))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Some(repo.to_path_buf()),
        Err(_) => None,
    }
}

pub fn is_held() -> bool {
    HELD_RUN_LOCK.get().is_some()
}

pub fn release_before_restart() {
    if let Some(lock_file) = HELD_RUN_LOCK.get() {
        lock_file.unlock().ok();
    }
}

fn open_lock_file(lock_path: &Path) -> Result<File> {
    let opened_for_write = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(lock_path);
    let write_error = match opened_for_write {
        Ok(lock_file) => return Ok(lock_file),
        Err(write_error) => write_error,
    };
    let opened_for_read = File::open(lock_path);
    opened_for_read
        .or(Err(write_error))
        .with_context(|| format!("Failed to open {}", lock_path.display()))
}

fn is_locking_unsupported(error: &std::io::Error) -> bool {
    let is_unsupported = error.kind() == std::io::ErrorKind::Unsupported;
    if is_unsupported {
        return true;
    }
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(rustix::io::Errno::NOLCK.raw_os_error())
    }
    #[cfg(not(unix))]
    {
        false
    }
}

fn put_back_files_set_aside_by_earlier_runs() {
    for (folder, max_depth) in list_folders_that_can_hold_files_set_aside() {
        crate::live_file::put_back_files_set_aside(&folder, max_depth);
    }
}

fn list_folders_that_can_hold_files_set_aside() -> Vec<(PathBuf, usize)> {
    let mut folders = Vec::new();
    let claude_dir = crate::sync::discovery::claude_home_dir();
    match claude_dir {
        Ok(claude_dir) => {
            let category_folders = REGISTRY.iter().flat_map(|category| match category.source {
                SourceSpec::Dir(folder) => vec![(claude_dir.join(folder), WHOLE_TREE)],
                SourceSpec::Files(files) => files
                    .iter()
                    .filter_map(|file| Path::new(file).parent())
                    .filter(|folder| !folder.as_os_str().is_empty())
                    .map(|folder| (claude_dir.join(folder), TOP_LEVEL_ONLY))
                    .collect(),
            });
            folders.extend(category_folders);
            folders.push((claude_dir, TOP_LEVEL_ONLY));
            folders.dedup();
        }
        Err(error) => log::warn!("{error:#}"),
    }
    let conflict_copies = crate::conflict::conflict_copies_root();
    match conflict_copies {
        Ok(conflict_copies) => folders.push((conflict_copies, WHOLE_TREE)),
        Err(error) => log::warn!("{error:#}"),
    }
    folders
}
