use claude_code_sync::conflict::Conflict;
use claude_code_sync::merge::merge_conversations;
use claude_code_sync::parser::{
    write_entries_to_file, ConversationEntry, ConversationSession, JsonLine,
};
use serde_json::json;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};
use tempfile::TempDir;

fn session_of<L: JsonLine>(name: &str, entries: Vec<L>) -> (TempDir, ConversationSession) {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join(format!("{name}.jsonl"));
    write_entries_to_file(&path, &entries).unwrap();
    let session = ConversationSession::from_file(&path).unwrap();
    (dir, session)
}

fn create_entry(
    uuid: &str,
    parent: Option<&str>,
    timestamp: &str,
    content: &str,
) -> ConversationEntry {
    ConversationEntry {
        entry_type: "user".to_string(),
        uuid: Some(uuid.to_string()),
        parent_uuid: parent.map(|s| s.to_string()),
        session_id: Some("test-session".to_string()),
        timestamp: Some(timestamp.to_string()),
        message: Some(json!({"text": content})),
        cwd: None,
        version: None,
        git_branch: None,
        extra: serde_json::Value::Null,
    }
}

#[test]
fn test_simple_extension() {
    let (_local_dir, local) = session_of(
        "test",
        vec![
            create_entry("A", None, "2025-01-01T00:00:00Z", "Message A"),
            create_entry("B", Some("A"), "2025-01-01T00:01:00Z", "Message B"),
        ],
    );

    let (_remote_dir, remote) = session_of(
        "test",
        vec![
            create_entry("A", None, "2025-01-01T00:00:00Z", "Message A"),
            create_entry("B", Some("A"), "2025-01-01T00:01:00Z", "Message B"),
            create_entry("C", Some("B"), "2025-01-01T00:02:00Z", "Message C"),
            create_entry("D", Some("C"), "2025-01-01T00:03:00Z", "Message D"),
        ],
    );

    let result = merge_conversations(&local, &remote).unwrap();

    println!("Merged {} messages", result.merged_entries.len());
    println!("Stats: {:?}", result.stats);

    for (i, entry) in result.merged_entries.iter().enumerate() {
        println!(
            "Entry {}: UUID={:?}, Parent={:?}",
            i, entry.uuid, entry.parent_uuid
        );
    }

    assert_eq!(
        result.merged_entries.len(),
        4,
        "Should have 4 messages after merge"
    );
}

#[test]
fn test_conversation_branch() {
    let (_local_dir, local) = session_of(
        "test",
        vec![
            create_entry("A", None, "2025-01-01T00:00:00Z", "Message A"),
            create_entry("B", Some("A"), "2025-01-01T00:01:00Z", "Message B"),
            create_entry(
                "C",
                Some("B"),
                "2025-01-01T00:02:00Z",
                "Message C - local branch",
            ),
        ],
    );

    let (_remote_dir, remote) = session_of(
        "test",
        vec![
            create_entry("A", None, "2025-01-01T00:00:00Z", "Message A"),
            create_entry("B", Some("A"), "2025-01-01T00:01:00Z", "Message B"),
            create_entry(
                "D",
                Some("B"),
                "2025-01-01T00:02:30Z",
                "Message D - remote branch",
            ),
        ],
    );

    let result = merge_conversations(&local, &remote).unwrap();

    println!("Merged {} messages", result.merged_entries.len());
    println!("Stats: {:?}", result.stats);
    println!("Branches detected: {}", result.stats.branches_detected);

    assert_eq!(
        result.merged_entries.len(),
        4,
        "Should have 4 messages with both branches"
    );

    assert!(
        result.stats.branches_detected > 0,
        "Should detect conversation branch"
    );
}

#[test]
fn test_edited_message_resolution() {
    let (_local_dir, local) = session_of(
        "test",
        vec![create_entry(
            "A",
            None,
            "2025-01-01T00:00:00Z",
            "Original message",
        )],
    );

    let (_remote_dir, remote) = session_of(
        "test",
        vec![create_entry(
            "A",
            None,
            "2025-01-01T00:05:00Z",
            "Edited message",
        )],
    );

    let result = merge_conversations(&local, &remote).unwrap();

    assert_eq!(result.merged_entries.len(), 1);

    let content = result.merged_entries[0].message.as_ref().unwrap()["text"]
        .as_str()
        .unwrap();
    assert_eq!(content, "Original message", "Should keep the local version");
}

#[test]
fn test_non_overlapping_additions() {
    let (_local_dir, local) = session_of(
        "test",
        vec![
            create_entry("A", None, "2025-01-01T00:00:00Z", "Message A"),
            create_entry("B", Some("A"), "2025-01-01T00:01:00Z", "Message B"),
            create_entry("C", Some("B"), "2025-01-01T00:02:00Z", "Local addition"),
        ],
    );

    let (_remote_dir, remote) = session_of(
        "test",
        vec![
            create_entry("A", None, "2025-01-01T00:00:00Z", "Message A"),
            create_entry("B", Some("A"), "2025-01-01T00:01:00Z", "Message B"),
            create_entry("D", Some("B"), "2025-01-01T00:02:30Z", "Remote addition"),
        ],
    );

    let result = merge_conversations(&local, &remote).unwrap();

    assert_eq!(result.merged_entries.len(), 4, "Should have both additions");
    assert!(result.stats.branches_detected > 0, "Should detect branch");
}

#[test]
fn test_real_conversation_data() {
    let test_file = "tests/fixtures/data/-tmp-test1/4dd02356-9e88-4c94-a858-20da56e2c0d3.jsonl";

    if !std::path::Path::new(test_file).exists() {
        println!("Skipping test - test data not found");
        return;
    }

    let session = ConversationSession::from_file(test_file).unwrap();

    println!(
        "Loaded real conversation with {} messages",
        session.message_count()
    );

    let entries = session.load_entries().unwrap();
    let midpoint = entries.len() / 2;

    let (_local_dir, local) = session_of(&session.session_id, entries[..midpoint].to_vec());
    let (_remote_dir, remote) = session_of(&session.session_id, entries.clone());

    let result = merge_conversations(&local, &remote).unwrap();

    println!("Merge result: {} messages", result.merged_entries.len());
    println!("Stats: {:?}", result.stats);

    assert_eq!(
        result.merged_entries.len(),
        entries.len(),
        "Should preserve all messages from extended conversation"
    );
}

#[test]
fn test_complex_branching_scenario() {
    let (_local_dir, local) = session_of(
        "test",
        vec![
            create_entry("A", None, "2025-01-01T00:00:00Z", "Root"),
            create_entry("B1", Some("A"), "2025-01-01T00:01:00Z", "Branch 1 from A"),
            create_entry(
                "C1",
                Some("B1"),
                "2025-01-01T00:02:00Z",
                "Continuation of B1",
            ),
        ],
    );

    let (_remote_dir, remote) = session_of(
        "test",
        vec![
            create_entry("A", None, "2025-01-01T00:00:00Z", "Root"),
            create_entry("B2", Some("A"), "2025-01-01T00:01:30Z", "Branch 2 from A"),
            create_entry(
                "C2",
                Some("B2"),
                "2025-01-01T00:02:30Z",
                "Continuation of B2",
            ),
            create_entry(
                "D2",
                Some("C2"),
                "2025-01-01T00:03:00Z",
                "Further continuation",
            ),
        ],
    );

    let result = merge_conversations(&local, &remote).unwrap();

    println!(
        "Complex branching result: {} messages",
        result.merged_entries.len()
    );
    println!("Branches detected: {}", result.stats.branches_detected);

    assert_eq!(
        result.merged_entries.len(),
        6,
        "Should have all unique messages"
    );

    assert!(
        result.stats.branches_detected > 0,
        "Should detect branching at A"
    );

    let uuids: Vec<String> = result
        .merged_entries
        .iter()
        .filter_map(|e| e.uuid.clone())
        .collect();

    for expected_uuid in &["A", "B1", "B2", "C1", "C2", "D2"] {
        assert!(
            uuids.contains(&expected_uuid.to_string()),
            "Should contain message {expected_uuid}"
        );
    }
}

#[test]
fn test_no_conflicts_when_identical() {
    let entries = vec![
        create_entry("A", None, "2025-01-01T00:00:00Z", "Message A"),
        create_entry("B", Some("A"), "2025-01-01T00:01:00Z", "Message B"),
        create_entry("C", Some("B"), "2025-01-01T00:02:00Z", "Message C"),
    ];

    let (_local_dir, local) = session_of("test", entries.clone());
    let (_remote_dir, remote) = session_of("test", entries.clone());

    let result = merge_conversations(&local, &remote).unwrap();

    assert_eq!(
        result.merged_entries.len(),
        3,
        "Should deduplicate identical messages"
    );
    assert_eq!(
        result.stats.branches_detected, 0,
        "No branches in linear conversation"
    );
}

#[test]
fn test_mixed_uuid_and_non_uuid_entries() {
    let (_local_dir, local) = session_of(
        "test",
        vec![
            create_entry("A", None, "2025-01-01T00:00:00Z", "User message"),
            ConversationEntry {
                entry_type: "file-history-snapshot".to_string(),
                uuid: None,
                parent_uuid: None,
                session_id: Some("test".to_string()),
                timestamp: Some("2025-01-01T00:00:30Z".to_string()),
                message: Some(json!({"snapshot": "data"})),
                cwd: None,
                version: None,
                git_branch: None,
                extra: serde_json::Value::Null,
            },
            create_entry("B", Some("A"), "2025-01-01T00:01:00Z", "Assistant response"),
        ],
    );

    let (_remote_dir, remote) = session_of(
        "test",
        vec![
            create_entry("A", None, "2025-01-01T00:00:00Z", "User message"),
            create_entry("B", Some("A"), "2025-01-01T00:01:00Z", "Assistant response"),
            create_entry("C", Some("B"), "2025-01-01T00:02:00Z", "Continuation"),
        ],
    );

    let result = merge_conversations(&local, &remote).unwrap();

    assert_eq!(
        result.merged_entries.len(),
        4,
        "Should merge UUID and non-UUID entries"
    );
}

const SNAPSHOT_LINE: &str = "{\"type\":\"file-history-snapshot\",\"messageId\":\"1\",\"snapshot\":{\"messageId\":\"1\",\"trackedFileBackups\":{},\"timestamp\":\"2025-01-01T00:00:00.000Z\"},\"isSnapshotUpdate\":false}\n";
const SUMMARY_LINE: &str = "{\"type\":\"summary\",\"summary\":\"t\",\"leafUuid\":\"2\"}\n";

fn raw_line(uuid: &str, parent: Option<&str>, time: &str) -> String {
    let parent = parent.map_or("null".to_string(), |p| format!("\"{p}\""));
    format!(
        "{{\"parentUuid\":{parent},\"type\":\"user\",\"uuid\":\"{uuid}\",\"sessionId\":\"s1\",\"timestamp\":\"2025-01-01T{time}.000Z\",\"message\":{{\"text\":\"{}\"}}}}\n",
        "x".repeat(80)
    )
}

struct RawPair {
    _root: TempDir,
    local_file: PathBuf,
    remote_file: PathBuf,
}

fn raw_pair(local: &str, remote: &str) -> RawPair {
    let root = TempDir::new().unwrap();
    let local_file = root.path().join("local/s1.jsonl");
    let remote_file = root.path().join("remote/s1.jsonl");
    for (path, content) in [(&local_file, local), (&remote_file, remote)] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }
    RawPair {
        _root: root,
        local_file,
        remote_file,
    }
}

fn smart_merge(pair: &RawPair) {
    let local = ConversationSession::from_file(&pair.local_file).unwrap();
    let remote = ConversationSession::from_file(&pair.remote_file).unwrap();
    Conflict::new(&local, &remote)
        .smart_merge_into_local_file(&local, &remote)
        .unwrap();
}

#[test]
fn smart_merge_keeps_local_lines_as_written_and_appends_remote_only_lines() {
    let local = format!(
        "{}{SNAPSHOT_LINE}{}{SUMMARY_LINE}",
        raw_line("1", None, "00:00:00"),
        raw_line("2", Some("1"), "00:01:00")
    );
    let child_with_skewed_clock = raw_line("3", Some("2"), "00:00:30");
    let remote = format!("{local}{child_with_skewed_clock}");
    let pair = raw_pair(&local, &remote);

    smart_merge(&pair);

    assert_eq!(fs::read_to_string(&pair.local_file).unwrap(), remote);
}

#[test]
fn smart_merge_leaves_a_local_transcript_with_the_same_entries_untouched() {
    let local = format!(
        "{}{SNAPSHOT_LINE}{}",
        raw_line("1", None, "00:00:00"),
        raw_line("2", Some("1"), "00:01:00")
    );
    let reserialized_remote = format!(
        "{SNAPSHOT_LINE}{}{}",
        raw_line("1", None, "00:00:00").replace("\"parentUuid\":null,", ""),
        raw_line("2", Some("1"), "00:01:00")
    );
    let pair = raw_pair(&local, &reserialized_remote);
    let last_week = SystemTime::now() - Duration::from_secs(7 * 86400);
    fs::File::options()
        .write(true)
        .open(&pair.local_file)
        .unwrap()
        .set_modified(last_week)
        .unwrap();
    let modified_before = fs::metadata(&pair.local_file).unwrap().modified().unwrap();

    smart_merge(&pair);

    assert_eq!(fs::read_to_string(&pair.local_file).unwrap(), local);
    assert_eq!(
        fs::metadata(&pair.local_file).unwrap().modified().unwrap(),
        modified_before,
        "a transcript that gains nothing is not rewritten"
    );
}

#[test]
fn smart_merge_takes_each_message_of_a_union_merged_remote_once() {
    let first = raw_line("1", None, "00:00:00");
    let second = raw_line("2", Some("1"), "00:01:00");
    let third = raw_line("3", Some("2"), "00:02:00");
    let local = format!("{first}{second}");
    let union_merged_remote = format!(
        "{local}{}{}{third}{}",
        first.replace("\"parentUuid\":null,", ""),
        second.replace("\"sessionId\":\"s1\",", ""),
        third.replace("\"sessionId\":\"s1\",", "")
    );
    let pair = raw_pair(&local, &union_merged_remote);

    let remote = ConversationSession::from_file(&pair.remote_file).unwrap();
    assert_eq!(remote.message_count(), 3);

    smart_merge(&pair);

    assert_eq!(
        fs::read_to_string(&pair.local_file).unwrap(),
        format!("{local}{third}")
    );
}

#[test]
fn smart_merge_keeps_every_local_line_of_a_repeated_uuid() {
    let first = raw_line("1", None, "00:00:00");
    let second = raw_line("2", Some("1"), "00:01:00");
    let second_reattached = raw_line("2", Some("other"), "00:01:00");
    let third = raw_line("3", Some("2"), "00:02:00");
    let local = format!("{first}{second}{second_reattached}");
    let remote = format!("{first}{second}{third}");
    let pair = raw_pair(&local, &remote);

    smart_merge(&pair);

    assert_eq!(
        fs::read_to_string(&pair.local_file).unwrap(),
        format!("{local}{third}")
    );
}
