use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use crate::merge;
use crate::parser::ConversationSession;

pub const CONFLICT_SUFFIX_PREFIX: &str = "conflict-";

const CONFLICT_COPIES_DIR_NAME: &str = "conflicts";

pub fn is_conflict_copy(path: &Path) -> bool {
    let copy_marker = format!("-{CONFLICT_SUFFIX_PREFIX}");
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.contains(&copy_marker))
}

pub fn conflict_copies_root() -> Result<PathBuf> {
    Ok(crate::config::ConfigManager::config_dir()?.join(CONFLICT_COPIES_DIR_NAME))
}

pub fn conflict_copies_dir(local_file: &Path) -> Result<PathBuf> {
    let projects_dir = crate::sync::discovery::claude_projects_dir()?;
    let transcript_dir = local_file.parent().unwrap_or_else(|| Path::new("."));
    let project_folder = match transcript_dir.strip_prefix(&projects_dir) {
        Ok(relative) => relative.to_path_buf(),
        Err(_) => transcript_dir
            .file_name()
            .map(PathBuf::from)
            .unwrap_or_default(),
    };

    Ok(conflict_copies_root()?.join(project_folder))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Conflict {
    pub session_id: String,

    pub local_file: PathBuf,

    pub remote_file: PathBuf,

    pub local_timestamp: Option<String>,

    pub remote_timestamp: Option<String>,

    pub local_message_count: usize,

    pub remote_message_count: usize,

    pub local_hash: String,

    pub remote_hash: String,

    #[serde(default)]
    pub local_summarized_bytes: u64,

    pub resolution: ConflictResolution,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ConflictResolution {
    SmartMerge { stats: merge::MergeStats },

    KeepBoth { renamed_remote_file: PathBuf },

    KeepLocal,

    KeepRemote,

    Pending,
}

impl Conflict {
    pub fn new(local: &ConversationSession, remote: &ConversationSession) -> Self {
        Conflict {
            session_id: local.session_id.clone(),
            local_file: local.file_path.clone(),
            remote_file: remote.file_path.clone(),
            local_timestamp: local.latest_timestamp().map(str::to_string),
            remote_timestamp: remote.latest_timestamp().map(str::to_string),
            local_message_count: local.message_count(),
            remote_message_count: remote.message_count(),
            local_hash: local.content_hash().to_string(),
            remote_hash: remote.content_hash().to_string(),
            local_summarized_bytes: local.summarized_bytes(),
            resolution: ConflictResolution::Pending,
            merge_error: None,
        }
    }

    pub fn smart_merge_into_local_file(
        &mut self,
        local_session: &ConversationSession,
        remote_session: &ConversationSession,
    ) -> Result<()> {
        let merge_result = merge::merge_conversations(local_session, remote_session)?;

        crate::parser::write_entries_to_file(&self.local_file, &merge_result.merged_entries)
            .with_context(|| {
                format!(
                    "Failed to write smart merged file: {}",
                    self.local_file.display()
                )
            })?;

        self.resolution = ConflictResolution::SmartMerge {
            stats: merge_result.stats,
        };

        Ok(())
    }

    pub fn resolve_keep_both(&mut self, conflict_suffix: &str) -> Result<PathBuf> {
        let local_file_name = self
            .local_file
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");

        let local_file_ext = self
            .local_file
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("jsonl");

        let copies_dir = conflict_copies_dir(&self.local_file)?;

        let new_name = format!("{local_file_name}-{conflict_suffix}.{local_file_ext}");
        let renamed_path = copies_dir.join(new_name);

        self.resolution = ConflictResolution::KeepBoth {
            renamed_remote_file: renamed_path.clone(),
        };

        Ok(renamed_path)
    }

    pub fn description(&self) -> String {
        format!(
            "Session {} has diverged:\n  Local: {} messages, last update: {}\n  Remote: {} messages, last update: {}",
            self.session_id,
            self.local_message_count,
            self.local_timestamp.as_deref().unwrap_or("unknown"),
            self.remote_message_count,
            self.remote_timestamp.as_deref().unwrap_or("unknown")
        )
    }
}

fn holds_every_line_of(local: &ConversationSession, remote: &ConversationSession) -> Result<bool> {
    let local_lines = local.load_entries()?;
    let remote_lines = remote.load_entries()?;
    let missing_lines = merge::lines_to_append(&local_lines, &remote_lines)?;
    Ok(missing_lines.is_empty())
}

pub struct ConflictDetector {
    conflicts: Vec<Conflict>,
}

impl ConflictDetector {
    pub fn new() -> Self {
        ConflictDetector {
            conflicts: Vec::new(),
        }
    }

    pub fn detect(&mut self, pairs: &[(&ConversationSession, &ConversationSession)]) {
        for (local, remote) in pairs {
            let same_content = local.content_hash() == remote.content_hash();
            if same_content {
                continue;
            }

            let settled = match holds_every_line_of(local, remote) {
                Ok(holds_every_line) => holds_every_line,
                Err(error) => {
                    log::debug!(
                        "Treating {} as diverged from the repo copy; failed to compare their lines: {error:#}",
                        local.file_path.display()
                    );
                    false
                }
            };
            if settled {
                continue;
            }

            self.conflicts.push(Conflict::new(local, remote));
        }
    }

    pub fn conflicts(&self) -> &[Conflict] {
        &self.conflicts
    }

    pub fn conflicts_mut(&mut self) -> &mut [Conflict] {
        &mut self.conflicts
    }

    pub fn has_conflicts(&self) -> bool {
        !self.conflicts.is_empty()
    }

    pub fn conflict_count(&self) -> usize {
        self.conflicts.len()
    }
}

impl Default for ConflictDetector {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ConversationEntry;

    fn create_test_session(
        dir: &tempfile::TempDir,
        session_id: &str,
        message_count: usize,
    ) -> ConversationSession {
        let mut entries = Vec::new();

        for i in 0..message_count {
            entries.push(ConversationEntry {
                entry_type: if i % 2 == 0 { "user" } else { "assistant" }.to_string(),
                uuid: Some(format!("uuid-{i}")),
                parent_uuid: if i > 0 {
                    Some(format!("uuid-{}", i - 1))
                } else {
                    None
                },
                session_id: Some(session_id.to_string()),
                timestamp: Some(format!("2025-01-01T{i:02}:00:00Z")),
                message: None,
                cwd: None,
                version: None,
                git_branch: None,
                extra: serde_json::Value::Null,
            });
        }

        let path = dir.path().join(format!("{session_id}.jsonl"));
        crate::parser::write_entries_to_file(&path, &entries).unwrap();
        ConversationSession::from_file(&path).unwrap()
    }

    #[test]
    fn test_conflict_detection() {
        let local_dir = tempfile::TempDir::new().unwrap();
        let remote_dir = tempfile::TempDir::new().unwrap();
        let local_session = create_test_session(&local_dir, "session-1", 5);
        let remote_session = create_test_session(&remote_dir, "session-1", 6);

        let mut detector = ConflictDetector::new();
        detector.detect(&[(&local_session, &remote_session)]);

        assert!(detector.has_conflicts());
        assert_eq!(detector.conflict_count(), 1);

        let conflict = &detector.conflicts()[0];
        assert_eq!(conflict.session_id, "session-1");
        assert_eq!(conflict.local_message_count, 5);
        assert_eq!(conflict.remote_message_count, 6);
    }

    #[test]
    fn test_no_conflict_same_content() {
        let local_dir = tempfile::TempDir::new().unwrap();
        let remote_dir = tempfile::TempDir::new().unwrap();
        let local_session = create_test_session(&local_dir, "session-1", 5);
        let remote_session = create_test_session(&remote_dir, "session-1", 5);

        let mut detector = ConflictDetector::new();
        detector.detect(&[(&local_session, &remote_session)]);

        assert!(!detector.has_conflicts());
    }
}
