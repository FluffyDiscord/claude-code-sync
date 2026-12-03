use anyhow::{anyhow, Context, Result};
use std::collections::{HashMap, HashSet};

use crate::parser::{ConversationSession, JsonLine, MessageCounter, TranscriptLine};

#[derive(Debug)]
pub struct MergeResult {
    pub merged_entries: Vec<TranscriptLine>,

    pub stats: MergeStats,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct MergeStats {
    pub local_messages: usize,

    pub remote_messages: usize,

    pub merged_messages: usize,

    pub branches_detected: usize,
}

pub struct SmartMerger<'a> {
    local: &'a [TranscriptLine],
    remote: &'a [TranscriptLine],
}

fn count_messages(entries: &[TranscriptLine]) -> usize {
    let mut messages = MessageCounter::default();
    for entry in entries {
        messages.add(entry);
    }
    messages.count()
}

fn count_branches(entries: &[TranscriptLine]) -> usize {
    let mut children_by_parent: HashMap<&str, HashSet<&str>> = HashMap::new();
    for entry in entries {
        if let (Some(uuid), Some(parent)) = (entry.uuid.as_deref(), entry.parent_uuid.as_deref()) {
            children_by_parent.entry(parent).or_default().insert(uuid);
        }
    }
    children_by_parent
        .values()
        .filter(|children| children.len() > 1)
        .count()
}

fn identity_of_untracked<L: JsonLine>(line: &L) -> Result<String> {
    serde_json::to_string(line.entry()).context("Failed to serialize conversation entry")
}

pub(crate) fn lines_to_append<'a, L: JsonLine>(
    local: &'a [TranscriptLine],
    remote: &'a [L],
) -> Result<Vec<&'a L>> {
    let mut known_uuids: HashSet<&str> = HashSet::new();
    let mut known_untracked: HashSet<String> = HashSet::new();
    for line in local {
        match line.uuid.as_deref() {
            Some(uuid) => {
                known_uuids.insert(uuid);
            }
            None => {
                known_untracked.insert(identity_of_untracked(line)?);
            }
        }
    }

    let mut appended = Vec::new();
    for line in remote {
        let is_new = match line.entry().uuid.as_deref() {
            Some(uuid) => known_uuids.insert(uuid),
            None => known_untracked.insert(identity_of_untracked(line)?),
        };
        if is_new {
            appended.push(line);
        }
    }

    Ok(appended)
}

impl<'a> SmartMerger<'a> {
    pub fn new(local: &'a [TranscriptLine], remote: &'a [TranscriptLine]) -> Self {
        SmartMerger { local, remote }
    }

    pub fn merge(&self) -> Result<MergeResult> {
        let mut merged_entries = self.local.to_vec();
        merged_entries.extend(
            lines_to_append(self.local, self.remote)?
                .into_iter()
                .cloned(),
        );

        let stats = MergeStats {
            local_messages: count_messages(self.local),
            remote_messages: count_messages(self.remote),
            merged_messages: count_messages(&merged_entries),
            branches_detected: count_branches(&merged_entries),
        };

        Ok(MergeResult {
            merged_entries,
            stats,
        })
    }
}

pub fn merge_conversations(
    local: &ConversationSession,
    remote: &ConversationSession,
) -> Result<MergeResult> {
    if local.session_id != remote.session_id {
        return Err(anyhow!(
            "Cannot merge conversations with different session IDs: {} vs {}",
            local.session_id,
            remote.session_id
        ));
    }

    let local_entries = local.load_entries()?;
    let remote_entries = remote.load_entries()?;

    SmartMerger::new(&local_entries, &remote_entries).merge()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::ConversationEntry;
    use serde_json::json;

    fn create_test_entry(uuid: &str, parent_uuid: Option<&str>, timestamp: &str) -> TranscriptLine {
        let entry = ConversationEntry {
            entry_type: "user".to_string(),
            uuid: Some(uuid.to_string()),
            parent_uuid: parent_uuid.map(|s| s.to_string()),
            session_id: Some("test-session".to_string()),
            timestamp: Some(timestamp.to_string()),
            message: Some(json!({"text": format!("Message {}", uuid)})),
            cwd: None,
            version: None,
            git_branch: None,
            extra: serde_json::Value::Null,
        };
        TranscriptLine {
            raw: serde_json::to_string(&entry).unwrap(),
            entry,
        }
    }

    fn uuids_of(result: &MergeResult) -> Vec<String> {
        result
            .merged_entries
            .iter()
            .filter_map(|e| e.uuid.clone())
            .collect()
    }

    #[test]
    fn test_merge_non_overlapping_messages() {
        let local_entries = vec![
            create_test_entry("1", None, "2025-01-01T00:00:00Z"),
            create_test_entry("2", Some("1"), "2025-01-01T00:01:00Z"),
        ];

        let remote_entries = vec![
            create_test_entry("1", None, "2025-01-01T00:00:00Z"),
            create_test_entry("2", Some("1"), "2025-01-01T00:01:00Z"),
            create_test_entry("3", Some("2"), "2025-01-01T00:02:00Z"),
            create_test_entry("4", Some("3"), "2025-01-01T00:03:00Z"),
        ];

        let result = SmartMerger::new(&local_entries, &remote_entries)
            .merge()
            .unwrap();

        assert_eq!(
            result.merged_entries.len(),
            4,
            "Should merge to 4 total messages"
        );
        assert_eq!(result.stats.merged_messages, 4);
        assert_eq!(result.stats.local_messages, 2);
        assert_eq!(result.stats.remote_messages, 4);
    }

    #[test]
    fn test_merge_with_branches() {
        let local_entries = vec![
            create_test_entry("1", None, "2025-01-01T00:00:00Z"),
            create_test_entry("2", Some("1"), "2025-01-01T00:01:00Z"),
            create_test_entry("3", Some("2"), "2025-01-01T00:02:00Z"),
        ];

        let remote_entries = vec![
            create_test_entry("1", None, "2025-01-01T00:00:00Z"),
            create_test_entry("2", Some("1"), "2025-01-01T00:01:00Z"),
            create_test_entry("4", Some("2"), "2025-01-01T00:02:30Z"),
        ];

        let result = SmartMerger::new(&local_entries, &remote_entries)
            .merge()
            .unwrap();

        assert!(
            result.stats.branches_detected > 0,
            "Should detect at least one branch"
        );
        assert_eq!(uuids_of(&result), vec!["1", "2", "3", "4"]);
    }

    #[test]
    fn test_merge_keeps_entries_whose_parent_is_missing_from_both_sides() {
        let local_entries = vec![
            create_test_entry("1", None, "2025-01-01T00:00:00Z"),
            create_test_entry("2", Some("1"), "2025-01-01T00:01:00Z"),
        ];

        let remote_entries = vec![
            create_test_entry("1", None, "2025-01-01T00:00:00Z"),
            create_test_entry("2", Some("1"), "2025-01-01T00:01:00Z"),
            create_test_entry("4", Some("compacted-away"), "2025-01-01T00:03:00Z"),
            create_test_entry("5", Some("4"), "2025-01-01T00:04:00Z"),
        ];

        let result = SmartMerger::new(&local_entries, &remote_entries)
            .merge()
            .unwrap();

        assert_eq!(uuids_of(&result), vec!["1", "2", "4", "5"]);
    }

    #[test]
    fn test_merge_keeps_entries_in_a_parent_cycle() {
        let local_entries = vec![
            create_test_entry("1", None, "2025-01-01T00:00:00Z"),
            create_test_entry("2", Some("1"), "2025-01-01T00:01:00Z"),
        ];

        let remote_entries = vec![
            create_test_entry("1", None, "2025-01-01T00:00:00Z"),
            create_test_entry("2", Some("1"), "2025-01-01T00:01:00Z"),
            create_test_entry("A", Some("B"), "2025-01-01T00:02:00Z"),
            create_test_entry("B", Some("A"), "2025-01-01T00:03:00Z"),
        ];

        let result = SmartMerger::new(&local_entries, &remote_entries)
            .merge()
            .unwrap();

        assert_eq!(uuids_of(&result), vec!["1", "2", "A", "B"]);
    }

    #[test]
    fn test_merge_keeps_local_order_and_appends_remote_entries_in_remote_order() {
        let local_entries: Vec<TranscriptLine> = ["r3", "r1", "r7", "r5"]
            .iter()
            .map(|uuid| create_test_entry(uuid, None, "2025-01-01T00:00:00Z"))
            .collect();
        let remote_entries: Vec<TranscriptLine> = ["r6", "r1", "r0", "r4", "r2"]
            .iter()
            .map(|uuid| create_test_entry(uuid, None, "2025-01-01T00:00:00Z"))
            .collect();

        let result = SmartMerger::new(&local_entries, &remote_entries)
            .merge()
            .unwrap();

        assert_eq!(
            uuids_of(&result),
            vec!["r3", "r1", "r7", "r5", "r6", "r0", "r4", "r2"]
        );
    }

    #[test]
    fn test_merge_keeps_the_local_version_of_a_shared_entry() {
        let local_entry = create_test_entry("1", None, "2025-01-01T00:00:00Z");
        let remote_entry = create_test_entry("1", None, "2025-01-01T00:01:00Z");

        let result = SmartMerger::new(std::slice::from_ref(&local_entry), &[remote_entry])
            .merge()
            .unwrap();

        assert_eq!(result.merged_entries.len(), 1);
        assert_eq!(result.merged_entries[0].raw, local_entry.raw);
    }
}
