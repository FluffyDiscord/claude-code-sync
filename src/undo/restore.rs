use anyhow::{anyhow, Context, Result};
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use tempfile::NamedTempFile;

use super::lines;
use super::snapshot::{read_if_present, Snapshot};

fn resolve_without_creating(path: &Path) -> Result<PathBuf> {
    if path.components().any(|c| c == Component::ParentDir) {
        return Err(anyhow!(
            "Security: Path traversal detected. Path {} contains '..'",
            path.display()
        ));
    }

    let mut existing = path;
    let mut tail: Vec<&OsStr> = Vec::new();

    while existing.symlink_metadata().is_err() {
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name);
                existing = parent;
            }
            _ => {
                return Err(anyhow!(
                    "Cannot resolve path for restore: {}",
                    path.display()
                ))
            }
        }
    }

    let mut resolved = existing.canonicalize().with_context(|| {
        format!(
            "Failed to canonicalize {} while restoring {}",
            existing.display(),
            path.display()
        )
    })?;

    for name in tail.iter().rev() {
        resolved.push(name);
    }

    Ok(resolved)
}

fn ensure_inside_allowed_roots(
    path: &Path,
    target: &Path,
    allowed_roots: &[PathBuf],
) -> Result<()> {
    if allowed_roots.iter().any(|root| target.starts_with(root)) {
        return Ok(());
    }
    let listed_roots: Vec<String> = allowed_roots
        .iter()
        .map(|root| root.display().to_string())
        .collect();
    Err(anyhow!(
        "Security: Path traversal detected. Path {} is outside allowed directories {}",
        path.display(),
        listed_roots.join(", ")
    ))
}

fn resolve_allowed_roots(allowed_base_dir: Option<&Path>) -> Result<Vec<PathBuf>> {
    let allowed_base = if let Some(base) = allowed_base_dir {
        base.canonicalize()
            .with_context(|| format!("Failed to canonicalize base directory: {}", base.display()))?
    } else {
        let home_dir = dirs::home_dir().context("Failed to get home directory")?;
        home_dir
            .canonicalize()
            .context("Failed to canonicalize home directory")?
    };

    let conflict_copies_root = crate::conflict::conflict_copies_root()
        .ok()
        .and_then(|root| resolve_without_creating(&root).ok());

    Ok(std::iter::once(allowed_base)
        .chain(conflict_copies_root)
        .collect())
}

const MAX_REWRITE_ATTEMPTS: usize = 5;

fn stage(target: &Path, content: &[u8]) -> Result<NamedTempFile> {
    let parent = target
        .parent()
        .with_context(|| format!("No parent directory for {}", target.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("Failed to create directory: {}", parent.display()))?;
    let mut staged = NamedTempFile::new_in(parent)
        .with_context(|| format!("Failed to create a temp file in {}", parent.display()))?;
    staged
        .write_all(content)
        .with_context(|| format!("Failed to write a temp file for {}", target.display()))?;
    if let Ok(existing) = fs::metadata(target) {
        fs::set_permissions(staged.path(), existing.permissions())?;
    }
    Ok(staged)
}

fn warn_kept(path_str: &str) {
    eprintln!("Warning: Kept {path_str}: it changed after the pull");
}

impl Snapshot {
    pub fn restore_with_base(&self, allowed_base_dir: Option<&Path>) -> Result<()> {
        self.restore_with_hook(allowed_base_dir, |_| {})
    }

    fn restore_whole_file(
        &self,
        path_str: &str,
        target: &Path,
        before_replace: &mut impl FnMut(&Path),
    ) -> Result<()> {
        let staged = stage(target, &self.files[path_str])?;
        before_replace(target);

        let current = read_if_present(target)?;
        if self.differs_from_pull_result(path_str, current.as_deref()) {
            warn_kept(path_str);
            return Ok(());
        }

        if !self.was_absent_after_pull(path_str) {
            staged
                .persist(target)
                .with_context(|| format!("Failed to restore file: {}", target.display()))?;
            return Ok(());
        }
        match staged.persist_noclobber(target) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == ErrorKind::AlreadyExists => {
                warn_kept(path_str);
                Ok(())
            }
            Err(error) => Err(error.error)
                .with_context(|| format!("Failed to restore file: {}", target.display())),
        }
    }

    fn remove_lines_added_by_pull(
        &self,
        path_str: &str,
        target: &Path,
        before_replace: &mut impl FnMut(&Path),
    ) -> Result<()> {
        let added: HashSet<String> = self.lines_added_by_pull[path_str].iter().cloned().collect();

        for _ in 0..MAX_REWRITE_ATTEMPTS {
            let Some(current) = read_if_present(target)? else {
                return Ok(());
            };
            let restored = lines::without_pull_lines(&self.files[path_str], &current, &added);
            if restored == current {
                return Ok(());
            }

            let staged = stage(target, &restored)?;
            before_replace(target);
            let rechecked = read_if_present(target)?;
            if rechecked.as_deref() == Some(&current[..]) {
                staged
                    .persist(target)
                    .with_context(|| format!("Failed to restore file: {}", target.display()))?;
                return Ok(());
            }
        }

        Err(anyhow!(
            "{} kept changing while undo removed the pulled lines, so it was left as it is",
            target.display()
        ))
    }

    fn restore_with_hook(
        &self,
        allowed_base_dir: Option<&Path>,
        mut before_replace: impl FnMut(&Path),
    ) -> Result<()> {
        let allowed_roots = resolve_allowed_roots(allowed_base_dir)?;

        let mut targets: HashMap<&str, PathBuf> = HashMap::new();
        for path_str in self.deleted_files.iter().chain(self.files.keys()) {
            let path = Path::new(path_str);
            let target = resolve_without_creating(path)?;
            ensure_inside_allowed_roots(path, &target, &allowed_roots)?;
            targets.insert(path_str, target);
        }

        for path_str in self.list_files_changed_since_pull() {
            warn_kept(&path_str);
        }

        for path_str in self.list_created_files_to_remove() {
            fs::remove_file(&path_str)
                .with_context(|| format!("Failed to delete file: {path_str}"))?;
        }

        for path_str in self.files.keys() {
            let target = &targets[path_str.as_str()];
            if self.removes_lines_added_by_pull(path_str) {
                self.remove_lines_added_by_pull(path_str, target, &mut before_replace)?;
            } else if !self.has_changed_since_pull(path_str) {
                self.restore_whole_file(path_str, target, &mut before_replace)?;
            }
        }

        Ok(())
    }

    pub fn restore(&self) -> Result<()> {
        self.restore_with_base(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::OperationType;
    use crate::undo::test_support::{create_test_file, metadata_only_snapshot};
    use tempfile::tempdir;
    use time::Duration;
    use uuid::Uuid;

    #[test]
    fn test_snapshot_restore() {
        let temp_dir = tempdir().unwrap();
        let file1 = create_test_file(temp_dir.path(), "file1.txt", "original content");

        let snapshot = Snapshot::create(OperationType::Pull, vec![&file1], None).unwrap();

        fs::write(&file1, "modified content").unwrap();
        assert_eq!(fs::read_to_string(&file1).unwrap(), "modified content");

        snapshot.restore_with_base(Some(temp_dir.path())).unwrap();

        assert_eq!(fs::read_to_string(&file1).unwrap(), "original content");
    }

    fn append_once(path: &Path, text: &str) -> impl FnMut(&Path) {
        let path = path.to_path_buf();
        let text = text.to_string();
        let mut appended = false;
        move |_| {
            if !appended {
                let mut content = fs::read(&path).unwrap();
                content.extend_from_slice(text.as_bytes());
                fs::write(&path, content).unwrap();
                appended = true;
            }
        }
    }

    #[test]
    fn test_restore_keeps_a_file_that_changes_right_before_its_write() {
        let temp_dir = tempdir().unwrap();
        let settings = create_test_file(temp_dir.path(), "settings.json", "before the pull");
        let mut snapshot = Snapshot::create(OperationType::Pull, vec![&settings], None).unwrap();
        fs::write(&settings, "written by the pull").unwrap();
        snapshot.record_pull_result(Vec::<String>::new()).unwrap();

        snapshot
            .restore_with_hook(Some(temp_dir.path()), append_once(&settings, " and edited"))
            .unwrap();

        assert_eq!(
            fs::read_to_string(&settings).unwrap(),
            "written by the pull and edited"
        );
    }

    #[test]
    fn test_restore_keeps_a_transcript_line_appended_right_before_its_write() {
        let temp_dir = tempdir().unwrap();
        let transcript = create_test_file(temp_dir.path(), "s.jsonl", "{\"uuid\":\"a\"}\n");
        let remote = create_test_file(temp_dir.path(), "remote.jsonl", "{\"uuid\":\"pulled\"}\n");
        let mut snapshot = Snapshot::create(OperationType::Pull, vec![&transcript], None).unwrap();
        snapshot
            .record_remote_transcript(&transcript, &remote)
            .unwrap();
        fs::write(&transcript, "{\"uuid\":\"a\"}\n{\"uuid\":\"pulled\"}\n").unwrap();
        snapshot.record_pull_result(Vec::<String>::new()).unwrap();

        snapshot
            .restore_with_hook(
                Some(temp_dir.path()),
                append_once(&transcript, "{\"uuid\":\"live\"}\n"),
            )
            .unwrap();

        assert_eq!(
            fs::read_to_string(&transcript).unwrap(),
            "{\"uuid\":\"a\"}\n{\"uuid\":\"live\"}\n"
        );
    }

    #[test]
    fn test_snapshot_restores_file_hierarchy() {
        let temp_dir = tempdir().unwrap();

        let nested_dir = temp_dir.path().join("dir1").join("dir2");
        fs::create_dir_all(&nested_dir).unwrap();
        let nested_file = nested_dir.join("deep.txt");
        fs::write(&nested_file, "deep content").unwrap();

        let snapshot = Snapshot::create(OperationType::Pull, vec![&nested_file], None).unwrap();

        fs::remove_dir_all(temp_dir.path().join("dir1")).unwrap();
        assert!(!nested_file.exists());

        snapshot.restore_with_base(Some(temp_dir.path())).unwrap();

        assert!(nested_file.exists());
        assert_eq!(fs::read_to_string(&nested_file).unwrap(), "deep content");
    }

    #[test]
    fn test_snapshot_path_traversal_protection() {
        let mut malicious_snapshot = metadata_only_snapshot(
            &Uuid::new_v4().to_string(),
            OperationType::Pull,
            Duration::ZERO,
        );

        let home = dirs::home_dir().unwrap();
        let evil_path = home.join("..").join("..").join("etc").join("passwd");

        malicious_snapshot.files.insert(
            evil_path.to_string_lossy().to_string(),
            b"malicious content".to_vec(),
        );

        let result = malicious_snapshot.restore();

        if let Err(err) = result {
            let err_msg = err.to_string();
            assert!(
                err_msg.contains("Security") || err_msg.contains("outside home"),
                "Error message should indicate security issue: {err_msg}"
            );
        } else {
            assert!(
                !PathBuf::from("/etc/passwd").exists()
                    || !fs::read_to_string("/etc/passwd")
                        .unwrap_or_default()
                        .contains("malicious")
            );
        }
    }

    #[test]
    fn test_restore_rejects_traversal_without_creating_anything() {
        let temp_dir = tempdir().unwrap();
        let allowed = temp_dir.path().join("allowed");
        fs::create_dir_all(&allowed).unwrap();

        let outside = temp_dir
            .path()
            .join("outside")
            .join("deep")
            .join("evil.txt");

        let mut snapshot = metadata_only_snapshot(
            &Uuid::new_v4().to_string(),
            OperationType::Pull,
            Duration::ZERO,
        );
        snapshot.files.insert(
            outside.to_string_lossy().to_string(),
            b"malicious content".to_vec(),
        );

        let err = snapshot
            .restore_with_base(Some(&allowed))
            .expect_err("restore must reject a path outside the allowed base")
            .to_string();
        assert!(
            err.contains("Security") || err.contains("outside"),
            "unexpected error: {err}"
        );

        assert!(!outside.exists(), "the rejected file must not be created");
        assert!(
            !outside.parent().unwrap().exists(),
            "the rejected file's parent directories must not be created either"
        );
    }

    #[test]
    fn test_restore_rejects_a_deletion_outside_the_base() {
        let temp_dir = tempdir().unwrap();
        let allowed = temp_dir.path().join("allowed");
        fs::create_dir_all(&allowed).unwrap();
        let outside = create_test_file(temp_dir.path(), "outside.txt", "keep me");

        let mut snapshot = metadata_only_snapshot(
            &Uuid::new_v4().to_string(),
            OperationType::Pull,
            Duration::ZERO,
        );
        snapshot
            .deleted_files
            .push(outside.to_string_lossy().to_string());

        let err = snapshot
            .restore_with_base(Some(&allowed))
            .expect_err("restore must reject a deletion outside the allowed base")
            .to_string();
        assert!(err.contains("Security"), "unexpected error: {err}");
        assert!(outside.exists());
    }

    #[test]
    fn test_restore_checks_every_path_before_deleting_anything() {
        let temp_dir = tempdir().unwrap();
        let allowed = temp_dir.path().join("allowed");
        fs::create_dir_all(&allowed).unwrap();
        let created = create_test_file(&allowed, "created.txt", "pulled");
        let outside = temp_dir.path().join("outside.txt");

        let mut snapshot = metadata_only_snapshot(
            &Uuid::new_v4().to_string(),
            OperationType::Pull,
            Duration::ZERO,
        );
        snapshot
            .deleted_files
            .push(created.to_string_lossy().to_string());
        snapshot
            .files
            .insert(outside.to_string_lossy().to_string(), b"old".to_vec());

        let err = snapshot
            .restore_with_base(Some(&allowed))
            .expect_err("restore must reject a path outside the allowed base")
            .to_string();
        assert!(err.contains("Security"), "unexpected error: {err}");
        assert!(
            created.exists(),
            "a rejected restore must not delete anything first"
        );
    }

    #[test]
    #[serial_test::serial]
    fn test_restore_removes_a_conflict_copy_kept_in_a_config_dir_outside_the_base() {
        let temp_dir = tempdir().unwrap();
        let allowed = temp_dir.path().join("home");
        fs::create_dir_all(&allowed).unwrap();
        let config_root = temp_dir.path().join("cfg");
        let config_dir = config_root.join("claude-code-sync");
        let copies_dir = config_dir.join("conflicts").join("-work-alpha");
        fs::create_dir_all(&copies_dir).unwrap();
        let copy = create_test_file(&copies_dir, "s1-conflict-20250101-000000.jsonl", "remote");
        let config_file = create_test_file(&config_dir, "config.toml", "kept");

        let previous = std::env::var_os("CLAUDE_CODE_SYNC_CONFIG_DIR");
        std::env::set_var("CLAUDE_CODE_SYNC_CONFIG_DIR", &config_root);

        let mut removes_copy = metadata_only_snapshot(
            &Uuid::new_v4().to_string(),
            OperationType::Pull,
            Duration::ZERO,
        );
        removes_copy
            .deleted_files
            .push(copy.to_string_lossy().to_string());
        let removed = removes_copy.restore_with_base(Some(&allowed));

        let mut touches_config = metadata_only_snapshot(
            &Uuid::new_v4().to_string(),
            OperationType::Pull,
            Duration::ZERO,
        );
        touches_config
            .files
            .insert(config_file.to_string_lossy().to_string(), b"evil".to_vec());
        let rejected = touches_config.restore_with_base(Some(&allowed));

        match previous {
            Some(value) => std::env::set_var("CLAUDE_CODE_SYNC_CONFIG_DIR", value),
            None => std::env::remove_var("CLAUDE_CODE_SYNC_CONFIG_DIR"),
        }

        removed.unwrap();
        assert!(!copy.exists());
        let err = rejected
            .expect_err("only the conflicts folder of the config dir is allowed")
            .to_string();
        assert!(err.contains("Security"), "unexpected error: {err}");
        assert_eq!(fs::read_to_string(&config_file).unwrap(), "kept");
    }

    #[test]
    fn test_restore_rejects_dotdot_in_a_path_that_does_not_exist() {
        let temp_dir = tempdir().unwrap();
        let allowed = temp_dir.path().join("allowed");
        fs::create_dir_all(&allowed).unwrap();

        let escape = allowed
            .join("nope")
            .join("..")
            .join("..")
            .join("escape.txt");

        let mut snapshot = metadata_only_snapshot(
            &Uuid::new_v4().to_string(),
            OperationType::Pull,
            Duration::ZERO,
        );
        snapshot
            .files
            .insert(escape.to_string_lossy().to_string(), b"escaped".to_vec());

        let err = snapshot
            .restore_with_base(Some(&allowed))
            .expect_err("restore must reject '..' in an unresolvable tail")
            .to_string();
        assert!(err.contains("Security"), "unexpected error: {err}");

        assert!(!temp_dir.path().join("escape.txt").exists());
    }

    #[cfg(unix)]
    #[test]
    fn test_restore_does_not_follow_a_dangling_symlink_out_of_the_base() {
        use std::os::unix::fs::symlink;

        let temp_dir = tempdir().unwrap();
        let allowed = temp_dir.path().join("allowed");
        fs::create_dir_all(&allowed).unwrap();

        let target_outside = temp_dir.path().join("victim.txt");
        let link = allowed.join("innocent.txt");
        symlink(&target_outside, &link).unwrap();
        assert!(!link.exists(), "symlink should be dangling");
        assert!(link.symlink_metadata().is_ok(), "but it is still an entry");

        let mut snapshot = metadata_only_snapshot(
            &Uuid::new_v4().to_string(),
            OperationType::Pull,
            Duration::ZERO,
        );
        snapshot
            .files
            .insert(link.to_string_lossy().to_string(), b"pwned".to_vec());

        let _ = snapshot.restore_with_base(Some(&allowed));

        assert!(
            !target_outside.exists(),
            "restore must not write through a dangling symlink to {}",
            target_outside.display()
        );
    }
}
