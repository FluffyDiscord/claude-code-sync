use std::fs;
use std::path::{Path, PathBuf};

use claude_code_sync::history::{OperationHistory, OperationRecord, OperationType};
use claude_code_sync::undo::{preview_undo_pull, undo_pull, Snapshot};
use tempfile::TempDir;

struct PulledThenNoOpPull {
    dir: TempDir,
    transcript: PathBuf,
    history_path: PathBuf,
}

fn pull_record(snapshot_path: Option<&Path>) -> OperationRecord {
    let mut record = OperationRecord::new(OperationType::Pull, Some("main".to_string()), vec![]);
    record.snapshot_path = snapshot_path.map(Path::to_path_buf);
    record
}

fn writing_pull_followed_by_a_no_op_pull() -> PulledThenNoOpPull {
    let dir = TempDir::new().unwrap();
    let transcript = dir.path().join("session.jsonl");
    let history_path = dir.path().join("history.json");
    fs::write(&transcript, "before the pull").unwrap();

    let mut snapshot = Snapshot::create(OperationType::Pull, vec![&transcript], None).unwrap();
    fs::write(&transcript, "written by the pull").unwrap();
    snapshot.record_pull_result(Vec::<String>::new()).unwrap();
    let snapshot_path = snapshot
        .save_to_disk(Some(&dir.path().join("snapshots")))
        .unwrap();

    let mut history = OperationHistory::from_path(Some(history_path.clone())).unwrap();
    history
        .add_operation(pull_record(Some(&snapshot_path)))
        .unwrap();
    history.add_operation(pull_record(None)).unwrap();

    PulledThenNoOpPull {
        dir,
        transcript,
        history_path,
    }
}

#[test]
fn undo_pull_undoes_the_newest_pull_with_a_snapshot_past_a_no_op_pull() {
    let setup = writing_pull_followed_by_a_no_op_pull();

    undo_pull(Some(setup.history_path.clone()), Some(setup.dir.path())).unwrap();

    assert_eq!(
        fs::read_to_string(&setup.transcript).unwrap(),
        "before the pull"
    );
    let history = OperationHistory::from_path(Some(setup.history_path)).unwrap();
    let remaining: Vec<bool> = history
        .operations
        .iter()
        .map(|op| op.snapshot_path.is_some())
        .collect();
    assert_eq!(
        remaining,
        vec![false],
        "only the no-op pull stays in history"
    );
}

#[test]
fn preview_undo_pull_shows_the_newest_pull_with_a_snapshot_past_a_no_op_pull() {
    let setup = writing_pull_followed_by_a_no_op_pull();

    let preview = preview_undo_pull(Some(setup.history_path)).unwrap();

    assert_eq!(
        preview.affected_files,
        vec![setup.transcript.to_string_lossy().to_string()]
    );
}

#[test]
fn history_never_evicts_a_pull_with_a_snapshot_for_no_op_records() {
    let dir = TempDir::new().unwrap();
    let history_path = dir.path().join("history.json");
    let snapshot_path = dir.path().join("snapshots/kept.json");

    let mut history = OperationHistory::from_path(Some(history_path.clone())).unwrap();
    history
        .add_operation(pull_record(Some(&snapshot_path)))
        .unwrap();
    for _ in 0..50 {
        history.add_operation(pull_record(None)).unwrap();
        history
            .add_operation(OperationRecord::new(OperationType::Push, None, vec![]))
            .unwrap();
    }

    let reloaded = OperationHistory::from_path(Some(history_path)).unwrap();
    let undoable_pull = reloaded
        .operations
        .iter()
        .find(|op| op.snapshot_path.is_some());
    assert_eq!(
        undoable_pull.and_then(|op| op.snapshot_path.clone()),
        Some(snapshot_path)
    );
    assert!(
        reloaded.len() > 5,
        "pushes and pulls each keep more than the old shared cap of 5"
    );
}

#[test]
fn undo_keeps_a_file_the_user_recreated_after_the_pull_deleted_it() {
    let dir = TempDir::new().unwrap();
    let skill = dir.path().join("SKILL.md");
    fs::write(&skill, "old skill from before the pull").unwrap();
    let mut snapshot = Snapshot::create(OperationType::Pull, vec![&skill], None).unwrap();

    fs::remove_file(&skill).unwrap();
    snapshot.record_pull_result(Vec::<String>::new()).unwrap();
    fs::write(&skill, "new skill the user wrote after the pull").unwrap();

    snapshot.restore_with_base(Some(dir.path())).unwrap();

    assert_eq!(
        fs::read_to_string(&skill).unwrap(),
        "new skill the user wrote after the pull"
    );
    assert_eq!(
        snapshot.list_files_changed_since_pull(),
        vec![skill.to_string_lossy().to_string()]
    );
}

fn transcript_line(uuid: &str) -> String {
    format!("{{\"uuid\":\"{uuid}\",\"type\":\"user\",\"message\":\"{uuid} text\"}}\n")
}

fn transcript(uuids: &[&str]) -> String {
    uuids.iter().map(|uuid| transcript_line(uuid)).collect()
}

fn append(path: &Path, text: &str) {
    let mut content = fs::read_to_string(path).unwrap();
    content.push_str(text);
    fs::write(path, content).unwrap();
}

#[test]
fn undo_keeps_a_line_a_live_session_wrote_between_the_snapshot_and_the_merge() {
    let dir = TempDir::new().unwrap();
    let local = dir.path().join("session.jsonl");
    let remote = dir.path().join("remote.jsonl");
    fs::write(&local, transcript(&["a", "b"])).unwrap();
    fs::write(&remote, transcript(&["a", "b", "r1", "r2"])).unwrap();

    let mut snapshot = Snapshot::create(OperationType::Pull, vec![&local], None).unwrap();
    snapshot.record_remote_transcript(&local, &remote).unwrap();
    append(&local, &transcript_line("live"));
    append(&local, &transcript(&["r1", "r2"]));
    snapshot.record_pull_result(Vec::<String>::new()).unwrap();

    snapshot.restore_with_base(Some(dir.path())).unwrap();

    assert_eq!(
        fs::read_to_string(&local).unwrap(),
        transcript(&["a", "b", "live"])
    );
}

#[test]
fn undo_removes_the_pulled_lines_and_keeps_lines_written_after_the_pull() {
    let dir = TempDir::new().unwrap();
    let local = dir.path().join("session.jsonl");
    let remote = dir.path().join("remote.jsonl");
    fs::write(&local, transcript(&["a", "b"])).unwrap();
    fs::write(&remote, transcript(&["a", "b", "r1", "r2"])).unwrap();

    let mut snapshot = Snapshot::create(OperationType::Pull, vec![&local], None).unwrap();
    snapshot.record_remote_transcript(&local, &remote).unwrap();
    append(&local, &transcript(&["r1", "r2"]));
    snapshot.record_pull_result(Vec::<String>::new()).unwrap();
    append(&local, &transcript_line("after"));

    snapshot.restore_with_base(Some(dir.path())).unwrap();

    assert_eq!(
        fs::read_to_string(&local).unwrap(),
        transcript(&["a", "b", "after"])
    );
    assert!(snapshot.list_files_changed_since_pull().is_empty());
}

fn prompt(text: &str) -> String {
    format!("{{\"display\":\"{text}\",\"pastedContents\":{{}},\"timestamp\":1764800000000,\"project\":\"/work\"}}\n")
}

#[test]
fn undo_keeps_history_prompts_typed_during_the_pull() {
    let dir = TempDir::new().unwrap();
    let history = dir.path().join("history.jsonl");
    fs::write(&history, prompt("before")).unwrap();

    let mut snapshot = Snapshot::create(OperationType::Pull, vec![&history], None).unwrap();
    append(&history, &prompt("typed during the pull"));
    append(&history, &prompt("pulled from another machine"));
    snapshot.record_pull_result(Vec::<String>::new()).unwrap();
    append(&history, &prompt("typed after the pull"));

    snapshot.restore_with_base(Some(dir.path())).unwrap();

    assert_eq!(
        fs::read_to_string(&history).unwrap(),
        [
            prompt("before"),
            prompt("typed during the pull"),
            prompt("pulled from another machine"),
            prompt("typed after the pull"),
        ]
        .concat()
    );
    assert_eq!(
        snapshot.list_files_changed_since_pull(),
        vec![history.to_string_lossy().to_string()]
    );
}

#[test]
fn undo_of_a_v0_5_7_snapshot_restores_the_whole_transcript() {
    use base64::Engine;

    let dir = TempDir::new().unwrap();
    let local = dir.path().join("session.jsonl");
    let before_pull = transcript(&["a"]);
    let after_pull = transcript(&["a", "r1"]);
    fs::write(&local, &after_pull).unwrap();
    let key = local.to_string_lossy().to_string();
    let written_by_0_5_7 = serde_json::json!({
        "snapshot_id": "4f1c2a9e-0000-4000-8000-000000000001",
        "timestamp": "2026-11-24T20:54:33Z",
        "operation_type": "pull",
        "files": {&key: base64::engine::general_purpose::STANDARD.encode(&before_pull)},
        "written_hashes": {&key: claude_code_sync::artifacts::tracked::hash_content(after_pull.as_bytes())},
    });

    let snapshot: Snapshot = serde_json::from_value(written_by_0_5_7).unwrap();
    snapshot.restore_with_base(Some(dir.path())).unwrap();

    assert_eq!(fs::read_to_string(&local).unwrap(), before_pull);
}
