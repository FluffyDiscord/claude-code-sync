use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use time::OffsetDateTime;

use super::summary::ConversationSummary;
use super::types::{OperationType, SyncOperation};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationRecord {
    pub operation_type: OperationType,

    #[serde(with = "time::serde::rfc3339")]
    pub timestamp: OffsetDateTime,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,

    pub affected_conversations: Vec<ConversationSummary>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot_path: Option<PathBuf>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit_hash: Option<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifact_counts: Vec<crate::artifacts::engine::CategoryCounts>,
}

impl OperationRecord {
    pub fn new(
        operation_type: OperationType,
        branch: Option<String>,
        affected_conversations: Vec<ConversationSummary>,
    ) -> Self {
        Self {
            operation_type,
            timestamp: OffsetDateTime::now_utc(),
            branch,
            affected_conversations,
            snapshot_path: None,
            commit_hash: None,
            artifact_counts: Vec::new(),
        }
    }

    pub fn has_undo_point(&self) -> bool {
        self.snapshot_path.is_some() || self.commit_hash.is_some()
    }

    pub fn operation_stats(&self) -> std::collections::HashMap<SyncOperation, usize> {
        let mut stats = std::collections::HashMap::new();
        for conv in &self.affected_conversations {
            *stats.entry(conv.operation).or_insert(0) += 1;
        }
        stats
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_old_record_json_without_artifact_counts_deserializes() {
        let old_json = r#"{
            "operation_type": "push",
            "timestamp": "2025-01-01T00:00:00Z",
            "affected_conversations": []
        }"#;
        let record: OperationRecord = serde_json::from_str(old_json).unwrap();
        assert!(record.artifact_counts.is_empty());
    }

    #[test]
    fn test_record_written_by_chrono_keeps_its_timestamp() {
        let written_by_0_5_6 = r#"{
            "operation_type": "push",
            "timestamp": "2026-11-24T20:54:33.239978500Z",
            "affected_conversations": []
        }"#;
        let with_offset =
            written_by_0_5_6.replace("20:54:33.239978500Z", "21:54:33.239978500+01:00");

        let record: OperationRecord = serde_json::from_str(written_by_0_5_6).unwrap();
        let offset_record: OperationRecord = serde_json::from_str(&with_offset).unwrap();

        assert_eq!(
            record.timestamp.unix_timestamp_nanos(),
            1_795_553_673_239_978_500
        );
        assert_eq!(
            crate::datetime::format_utc(record.timestamp, crate::datetime::DATE_SECONDS_UTC),
            "2026-11-24 20:54:33 UTC"
        );
        assert_eq!(offset_record.timestamp, record.timestamp);
    }

    #[test]
    fn test_artifact_counts_round_trip_and_stay_absent_when_empty() {
        use crate::artifacts::engine::CategoryCounts;
        use crate::artifacts::registry::CategoryId;

        let mut record = OperationRecord::new(OperationType::Push, None, vec![]);
        let json = serde_json::to_string(&record).unwrap();
        assert!(
            !json.contains("artifact_counts"),
            "empty counts are skipped so old versions can still parse the file"
        );

        record.artifact_counts = vec![CategoryCounts {
            category: CategoryId::Skills,
            added: 2,
            modified: 1,
            unchanged: 0,
            skipped: 0,
            merged_entries: 0,
            deleted: 0,
        }];
        let json = serde_json::to_string(&record).unwrap();
        let back: OperationRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back.artifact_counts, record.artifact_counts);
    }

    #[test]
    fn test_operation_record_creation() {
        let conversations = vec![
            ConversationSummary::new(
                "session-1".to_string(),
                "path/1".to_string(),
                None,
                5,
                SyncOperation::Added,
            )
            .unwrap(),
            ConversationSummary::new(
                "session-2".to_string(),
                "path/2".to_string(),
                None,
                10,
                SyncOperation::Modified,
            )
            .unwrap(),
        ];

        let record = OperationRecord::new(
            OperationType::Push,
            Some("main".to_string()),
            conversations.clone(),
        );

        assert_eq!(record.operation_type, OperationType::Push);
        assert_eq!(record.branch, Some("main".to_string()));
        assert_eq!(record.affected_conversations.len(), 2);
        assert!(record.snapshot_path.is_none());
    }

    #[test]
    fn test_operation_record_stats() {
        let conversations = vec![
            ConversationSummary::new(
                "s1".to_string(),
                "p1".to_string(),
                None,
                5,
                SyncOperation::Added,
            )
            .unwrap(),
            ConversationSummary::new(
                "s2".to_string(),
                "p2".to_string(),
                None,
                10,
                SyncOperation::Added,
            )
            .unwrap(),
            ConversationSummary::new(
                "s3".to_string(),
                "p3".to_string(),
                None,
                15,
                SyncOperation::Modified,
            )
            .unwrap(),
            ConversationSummary::new(
                "s4".to_string(),
                "p4".to_string(),
                None,
                20,
                SyncOperation::Conflict,
            )
            .unwrap(),
        ];

        let record = OperationRecord::new(OperationType::Push, None, conversations);
        let stats = record.operation_stats();

        assert_eq!(stats.get(&SyncOperation::Added), Some(&2));
        assert_eq!(stats.get(&SyncOperation::Modified), Some(&1));
        assert_eq!(stats.get(&SyncOperation::Conflict), Some(&1));
    }

    #[test]
    fn test_operation_record_with_snapshot() {
        let mut record =
            OperationRecord::new(OperationType::Pull, Some("main".to_string()), vec![]);

        record.snapshot_path = Some(PathBuf::from("/tmp/snapshot.tar.gz"));

        let json = serde_json::to_string(&record).unwrap();
        let deserialized: OperationRecord = serde_json::from_str(&json).unwrap();

        assert_eq!(
            deserialized.snapshot_path,
            Some(PathBuf::from("/tmp/snapshot.tar.gz"))
        );
    }
}
