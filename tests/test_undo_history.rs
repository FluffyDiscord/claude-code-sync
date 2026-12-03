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
