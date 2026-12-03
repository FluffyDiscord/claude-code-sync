mod common;

use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use walkdir::WalkDir;

use claude_code_sync::git::GitRepo;
use claude_code_sync::history::{
    ConversationSummary, OperationHistory, OperationType, SyncOperation,
};
use claude_code_sync::parser::ConversationSession;
use claude_code_sync::sync::SyncState;
use claude_code_sync::undo::{undo_pull, undo_push, Snapshot};

const TEST_DATA_DIR: &str = "data";

fn copy_test_data(dest_projects_dir: &Path) -> anyhow::Result<()> {
    let test_data = Path::new(TEST_DATA_DIR);

    for entry in fs::read_dir(test_data)? {
        let entry = entry?;
        let path = entry.path();

        if path.is_dir() {
            let dir_name = path.file_name().unwrap();
            let dest_dir = dest_projects_dir.join(dir_name);

            fs::create_dir_all(&dest_dir)?;

            for file_entry in WalkDir::new(&path).max_depth(1) {
                let file_entry = file_entry?;
                let file_path = file_entry.path();

                if file_path.is_file()
                    && file_path.extension().and_then(|s| s.to_str()) == Some("jsonl")
                {
                    let file_name = file_path.file_name().unwrap();
                    let dest_file = dest_dir.join(file_name);
                    fs::copy(file_path, dest_file)?;
                }
            }
        }
    }

    Ok(())
}

fn create_test_sync_state(sync_repo_path: &Path, state_dir: &Path) -> anyhow::Result<PathBuf> {
    let state = SyncState {
        sync_repo_path: sync_repo_path.to_path_buf(),
        has_remote: false,
        is_cloned_repo: false,
    };

    let state_file = state_dir.join("state.json");
    fs::create_dir_all(state_dir)?;

    let content = serde_json::to_string_pretty(&state)?;
    fs::write(&state_file, content)?;

    Ok(state_file)
}

fn count_jsonl_files(dir: &Path) -> usize {
    WalkDir::new(dir)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|s| s.to_str()) == Some("jsonl"))
        .count()
}

fn discover_test_sessions(base_path: &Path) -> anyhow::Result<Vec<ConversationSession>> {
    let mut sessions = Vec::new();

    for entry in WalkDir::new(base_path)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
    {
        let path = entry.path();

        if path.extension().and_then(|s| s.to_str()) == Some("jsonl") {
            match ConversationSession::from_file(path) {
                Ok(session) => sessions.push(session),
                Err(e) => log::warn!("Failed to parse {}: {}", path.display(), e),
            }
        }
    }

    Ok(sessions)
}

fn create_test_filter_config(config_dir: &Path) -> anyhow::Result<()> {
    use claude_code_sync::filter::FilterConfig;

    let filter = FilterConfig::default();
    let filter_path = config_dir.join("filter.json");

    fs::create_dir_all(config_dir)?;
    let content = serde_json::to_string_pretty(&filter)?;
    fs::write(&filter_path, content)?;

    Ok(())
}

#[test]
fn test_full_push_pull_cycle() {
    let sync_repo_dir = TempDir::new().unwrap();
    let claude_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();

    let sync_repo_path = sync_repo_dir.path();
    let claude_projects_dir = claude_dir.path().join("projects");
    fs::create_dir_all(&claude_projects_dir).unwrap();

    copy_test_data(&claude_projects_dir).unwrap();

    let file_count = count_jsonl_files(&claude_projects_dir);
    assert!(
        file_count >= 5,
        "Expected at least 5 test files, found {file_count}"
    );

    let repo = GitRepo::init(sync_repo_path).unwrap();

    let readme_path = sync_repo_path.join("README.md");
    fs::write(&readme_path, "# Claude Sync Test Repo\n").unwrap();
    repo.stage_all().unwrap();
    repo.commit("Initial commit").unwrap();

    let _state_file = create_test_sync_state(sync_repo_path, config_dir.path()).unwrap();
    create_test_filter_config(config_dir.path()).unwrap();

    std::env::set_var("HOME", config_dir.path());

    let original_sessions = discover_test_sessions(&claude_projects_dir).unwrap();
    assert!(
        original_sessions.len() >= 5,
        "Should have at least 5 test sessions"
    );

    let projects_dir = sync_repo_path.join("projects");
    fs::create_dir_all(&projects_dir).unwrap();

    for session in &original_sessions {
        let relative_path = Path::new(&session.file_path)
            .strip_prefix(&claude_projects_dir)
            .unwrap_or(Path::new(&session.file_path));

        let dest_path = projects_dir.join(relative_path);

        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }

        session.copy_to(&dest_path).unwrap();
    }

    repo.stage_all().unwrap();
    let has_changes = repo.has_changes().unwrap();
    assert!(has_changes, "Should have changes to commit");

    repo.commit("Test push").unwrap();

    let history_path = config_dir
        .path()
        .join(".claude-code-sync")
        .join("operation-history.json");
    let history = OperationHistory::from_path(Some(history_path.clone())).unwrap();

    let mut conversations = Vec::new();
    for session in &original_sessions {
        let relative_path = Path::new(&session.file_path)
            .strip_prefix(&claude_projects_dir)
            .unwrap_or(Path::new(&session.file_path))
            .to_string_lossy()
            .to_string();

        let summary = ConversationSummary::new(
            session.session_id.clone(),
            relative_path,
            session.latest_timestamp().map(str::to_string),
            session.message_count(),
            SyncOperation::Added,
        )
        .unwrap();

        conversations.push(summary);
    }

    let push_record = claude_code_sync::history::OperationRecord::new(
        OperationType::Push,
        Some("main".to_string()),
        conversations,
    );

    let mut history_loaded = history;
    history_loaded.operations.insert(0, push_record);
    history_loaded.save_to(Some(history_path.clone())).unwrap();

    let history = OperationHistory::from_path(Some(history_path.clone())).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(
        history.get_last_operation().unwrap().operation_type,
        OperationType::Push
    );

    let sync_sessions = discover_test_sessions(&projects_dir).unwrap();
    assert_eq!(sync_sessions.len(), original_sessions.len());

    let modified_id = sync_sessions.first().unwrap().session_id.clone();
    {
        let first_session = sync_sessions.first().unwrap();
        let session_path = projects_dir.join(&first_session.file_path);
        let content = fs::read_to_string(&session_path).unwrap();
        let modified_content = format!("{}\n{{\"type\":\"user\",\"uuid\":\"test-uuid\",\"sessionId\":\"{}\",\"timestamp\":\"2025-10-18T00:00:00Z\"}}\n",
            content.trim(), modified_id);
        fs::write(&session_path, modified_content).unwrap();

        repo.stage_all().unwrap();
        repo.commit("Modified conversation").unwrap();
    }

    let machine2_dir = TempDir::new().unwrap();
    let machine2_projects = machine2_dir.path().join("projects");
    fs::create_dir_all(&machine2_projects).unwrap();

    for session in &original_sessions {
        let relative_path = Path::new(&session.file_path)
            .strip_prefix(&claude_projects_dir)
            .unwrap_or(Path::new(&session.file_path));

        let dest_path = machine2_projects.join(relative_path);

        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }

        session.copy_to(&dest_path).unwrap();
    }

    let sync_sessions_after_modify = discover_test_sessions(&projects_dir).unwrap();
    for session in &sync_sessions_after_modify {
        let relative_path = Path::new(&session.file_path)
            .strip_prefix(&projects_dir)
            .unwrap_or(Path::new(&session.file_path));

        let dest_path = machine2_projects.join(relative_path);

        if let Some(parent) = dest_path.parent() {
            fs::create_dir_all(parent).unwrap();
        }

        session.copy_to(&dest_path).unwrap();
    }

    let machine2_sessions = discover_test_sessions(&machine2_projects).unwrap();
    assert_eq!(machine2_sessions.len(), sync_sessions_after_modify.len());

    let modified_id = &modified_id;
    let pulled = machine2_sessions
        .iter()
        .find(|session| &session.session_id == modified_id)
        .expect("the modified session reached the second machine");
    let before_pull = original_sessions
        .iter()
        .find(|session| &session.session_id == modified_id)
        .expect("the modified session was there before the pull");
    assert!(
        pulled.message_count() > before_pull.message_count(),
        "Modified session should have more messages"
    );

    std::env::remove_var("HOME");
}

#[test]
fn test_undo_pull_restores_files() {
    let test_dir = TempDir::new().unwrap();
    let history_path = test_dir.path().join("history.json");
    let snapshots_dir = test_dir.path().join("snapshots");
    let claude_dir = test_dir.path().join("claude_projects");

    fs::create_dir_all(&claude_dir).unwrap();
    fs::create_dir_all(&snapshots_dir).unwrap();

    let conv_file = claude_dir.join("test-conversation.jsonl");
    let original_content = r#"{"type":"user","uuid":"1","sessionId":"test-session","timestamp":"2025-01-01T00:00:00Z"}
{"type":"assistant","uuid":"2","sessionId":"test-session","timestamp":"2025-01-01T00:01:00Z"}
"#;
    fs::write(&conv_file, original_content).unwrap();

    let snapshot = Snapshot::create(OperationType::Pull, vec![&conv_file], None).unwrap();

    let snapshot_path = snapshot.save_to_disk(Some(&snapshots_dir)).unwrap();

    let mut history = OperationHistory::from_path(Some(history_path.clone())).unwrap();

    let conv_summary = ConversationSummary::new(
        "test-session".to_string(),
        "test-conversation.jsonl".to_string(),
        Some("2025-01-01T00:01:00Z".to_string()),
        2,
        SyncOperation::Modified,
    )
    .unwrap();

    let mut pull_record = claude_code_sync::history::OperationRecord::new(
        OperationType::Pull,
        Some("main".to_string()),
        vec![conv_summary],
    );
    pull_record.snapshot_path = Some(snapshot_path.clone());

    history.operations.insert(0, pull_record);
    history.save_to(Some(history_path.clone())).unwrap();

    let modified_content = r#"{"type":"user","uuid":"1","sessionId":"test-session","timestamp":"2025-01-01T00:00:00Z"}
{"type":"assistant","uuid":"2","sessionId":"test-session","timestamp":"2025-01-01T00:01:00Z"}
{"type":"user","uuid":"3","sessionId":"test-session","timestamp":"2025-01-01T00:02:00Z"}
"#;
    fs::write(&conv_file, modified_content).unwrap();

    let content_after_pull = fs::read_to_string(&conv_file).unwrap();
    assert_eq!(content_after_pull, modified_content);

    let result = undo_pull(Some(history_path.clone()), Some(test_dir.path())).unwrap();
    assert!(result.contains("Successfully undone"));

    let content_after_undo = fs::read_to_string(&conv_file).unwrap();
    assert_eq!(content_after_undo, original_content);

    let history_after_undo = OperationHistory::from_path(Some(history_path)).unwrap();
    assert_eq!(
        history_after_undo.len(),
        0,
        "Pull operation should be removed from history"
    );

    assert!(
        !snapshot_path.exists(),
        "Snapshot should be deleted after successful undo"
    );
}

#[test]
fn test_undo_push_resets_repo() {
    let test_dir = TempDir::new().unwrap();
    let history_path = test_dir.path().join("history.json");
    let snapshots_dir = test_dir.path().join("snapshots");

    let repo = GitRepo::init(test_dir.path()).unwrap();

    let file1 = test_dir.path().join("file1.txt");
    fs::write(&file1, "initial content").unwrap();
    repo.stage_all().unwrap();
    repo.commit("Initial commit").unwrap();

    let initial_commit_hash = repo.current_commit_hash().unwrap();

    let file2 = test_dir.path().join("file2.txt");
    fs::write(&file2, "new content").unwrap();
    repo.stage_all().unwrap();
    repo.commit("Second commit").unwrap();

    let second_commit_hash = repo.current_commit_hash().unwrap();
    assert_ne!(initial_commit_hash, second_commit_hash);

    let commit_hash = repo.current_commit_hash().ok();
    let mut snapshot =
        Snapshot::create(OperationType::Push, vec![&file2], commit_hash.as_deref()).unwrap();

    snapshot.git_commit_hash = Some(initial_commit_hash.clone());
    snapshot.branch = Some("master".to_string());

    let snapshot_path = snapshot.save_to_disk(Some(&snapshots_dir)).unwrap();

    let mut history = OperationHistory::from_path(Some(history_path.clone())).unwrap();

    let conv_summary = ConversationSummary::new(
        "test-session".to_string(),
        "file2.txt".to_string(),
        None,
        1,
        SyncOperation::Added,
    )
    .unwrap();

    let mut push_record = claude_code_sync::history::OperationRecord::new(
        OperationType::Push,
        Some("master".to_string()),
        vec![conv_summary],
    );
    push_record.snapshot_path = Some(snapshot_path.clone());

    history.operations.insert(0, push_record);
    history.save_to(Some(history_path.clone())).unwrap();

    let current_hash_before_undo = repo.current_commit_hash().unwrap();
    assert_eq!(current_hash_before_undo, second_commit_hash);

    let result = undo_push(test_dir.path(), Some(history_path.clone())).unwrap();
    assert!(result.contains("Successfully undone"));
    assert!(result.contains(&initial_commit_hash[..8]));

    let reopened_repo = GitRepo::open(test_dir.path()).unwrap();
    let current_hash_after = reopened_repo.current_commit_hash().unwrap();
    assert_eq!(current_hash_after, initial_commit_hash);

    let history_after_undo = OperationHistory::from_path(Some(history_path)).unwrap();
    assert_eq!(
        history_after_undo.len(),
        0,
        "Push operation should be removed from history"
    );

    assert!(
        !snapshot_path.exists(),
        "Snapshot should be deleted after successful undo"
    );
}

fn pair_by_location<'a>(
    local_sessions: &'a [ConversationSession],
    local_root: &Path,
    remote_sessions: &'a [ConversationSession],
    remote_root: &Path,
) -> Vec<(&'a ConversationSession, &'a ConversationSession)> {
    remote_sessions
        .iter()
        .filter_map(|remote| {
            let relative = remote.file_path.strip_prefix(remote_root).ok()?;
            let local = local_sessions
                .iter()
                .find(|local| local.file_path == local_root.join(relative))?;
            Some((local, remote))
        })
        .collect()
}

#[test]
fn a_session_id_shared_by_two_projects_is_not_a_conflict() {
    use claude_code_sync::conflict::ConflictDetector;

    let local_dir = TempDir::new().unwrap();
    let remote_dir = TempDir::new().unwrap();
    let session_file = "e9ab1c40-0000-4000-8000-000000000001.jsonl";

    for (root, project, marker) in [
        (local_dir.path(), "first-project", "one"),
        (local_dir.path(), "second-project", "two"),
        (remote_dir.path(), "first-project", "one"),
        (remote_dir.path(), "second-project", "two"),
    ] {
        let path = root.join(project).join(session_file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!(
                "{{\"type\":\"user\",\"uuid\":\"{marker}\",\"sessionId\":\"shared\",\"timestamp\":\"2025-01-01T00:00:00Z\"}}\n"
            ),
        )
        .unwrap();
    }

    let local_sessions = discover_test_sessions(local_dir.path()).unwrap();
    let remote_sessions = discover_test_sessions(remote_dir.path()).unwrap();
    assert_eq!(local_sessions.len(), 2);

    let mut detector = ConflictDetector::new();
    detector.detect(&pair_by_location(
        &local_sessions,
        local_dir.path(),
        &remote_sessions,
        remote_dir.path(),
    ));

    assert!(
        !detector.has_conflicts(),
        "each transcript matches its own copy"
    );
}

#[test]
#[serial_test::serial]
fn test_conflict_handling() {
    use claude_code_sync::conflict::ConflictDetector;

    let machine1_dir = TempDir::new().unwrap();
    let machine2_dir = TempDir::new().unwrap();
    let sync_repo_dir = TempDir::new().unwrap();
    let config_dir = TempDir::new().unwrap();
    let _restore = common::EnvRestore::capture();
    common::point_env_at(machine2_dir.path(), machine2_dir.path(), config_dir.path());

    let m1_projects = machine1_dir.path().join("projects");
    let m2_projects = machine2_dir.path().join("projects");
    let sync_projects = sync_repo_dir.path().join("projects");

    fs::create_dir_all(&m1_projects).unwrap();
    fs::create_dir_all(&m2_projects).unwrap();
    fs::create_dir_all(&sync_projects).unwrap();

    let session_id = "shared-session-123";
    let base_content = r#"{"type":"user","uuid":"1","sessionId":"shared-session-123","timestamp":"2025-01-01T00:00:00Z"}
{"type":"assistant","uuid":"2","sessionId":"shared-session-123","timestamp":"2025-01-01T00:01:00Z"}
"#;

    let m1_file = m1_projects.join("test").join(format!("{session_id}.jsonl"));
    let m2_file = m2_projects.join("test").join(format!("{session_id}.jsonl"));

    fs::create_dir_all(m1_file.parent().unwrap()).unwrap();
    fs::create_dir_all(m2_file.parent().unwrap()).unwrap();

    fs::write(&m1_file, base_content).unwrap();
    fs::write(&m2_file, base_content).unwrap();

    let m1_modified = format!(
        "{}{}\n",
        base_content,
        r#"{"type":"user","uuid":"3","sessionId":"shared-session-123","timestamp":"2025-01-01T00:02:00Z"}"#
    );
    fs::write(&m1_file, &m1_modified).unwrap();

    let m1_session = ConversationSession::from_file(&m1_file).unwrap();
    let sync_file = sync_projects
        .join("test")
        .join(format!("{session_id}.jsonl"));
    fs::create_dir_all(sync_file.parent().unwrap()).unwrap();
    m1_session.copy_to(&sync_file).unwrap();

    let m2_modified = format!(
        "{}{}\n",
        base_content,
        r#"{"type":"user","uuid":"4","sessionId":"shared-session-123","timestamp":"2025-01-01T00:03:00Z"}"#
    );
    fs::write(&m2_file, &m2_modified).unwrap();

    let local_sessions = discover_test_sessions(&m2_projects).unwrap();
    let remote_sessions = discover_test_sessions(&sync_projects).unwrap();

    let mut detector = ConflictDetector::new();
    detector.detect(&pair_by_location(
        &local_sessions,
        &m2_projects,
        &remote_sessions,
        &sync_projects,
    ));

    assert!(detector.has_conflicts(), "Should detect conflict");
    assert_eq!(detector.conflict_count(), 1);

    let conflict = &detector.conflicts()[0];
    assert_eq!(conflict.session_id, session_id);
    assert_ne!(conflict.local_hash, conflict.remote_hash);

    let renames: Vec<_> = detector
        .conflicts_mut()
        .iter_mut()
        .map(|conflict| {
            conflict
                .resolve_keep_both("conflict-20250101-000000")
                .unwrap()
        })
        .collect();
    assert_eq!(renames.len(), 1);

    let renamed = &renames[0];

    assert!(renamed.to_string_lossy().contains("conflict-"));
    assert!(renamed.to_string_lossy().contains(".jsonl"));
    assert_eq!(
        renamed.parent().unwrap(),
        config_dir.path().join("claude-code-sync/conflicts/test"),
        "Remote copy must land in the tool's own conflicts folder for the project"
    );
    assert!(
        !renamed.starts_with(&m2_projects),
        "Remote copy must stay out of the Claude projects folder, or push syncs it"
    );
    assert!(
        !renamed.starts_with(&sync_projects),
        "Remote copy must not be written into the sync repo"
    );

    let remote_session = remote_sessions.first().unwrap();
    remote_session.copy_to(renamed).unwrap();

    assert!(m2_file.exists(), "Local version should remain");
    assert!(renamed.exists(), "Renamed remote version should exist");

    let local_content = fs::read_to_string(&m2_file).unwrap();
    let remote_content = fs::read_to_string(renamed).unwrap();
    assert_ne!(local_content, remote_content);
}

#[test]
fn test_operation_history_tracking() {
    let test_dir = TempDir::new().unwrap();
    let history_path = test_dir.path().join("history.json");

    let mut history = OperationHistory::from_path(Some(history_path.clone())).unwrap();

    let push_conv = ConversationSummary::new(
        "session-1".to_string(),
        "path/conv1.jsonl".to_string(),
        Some("2025-01-01T10:00:00Z".to_string()),
        5,
        SyncOperation::Added,
    )
    .unwrap();

    let push_record = claude_code_sync::history::OperationRecord::new(
        OperationType::Push,
        Some("main".to_string()),
        vec![push_conv.clone()],
    );

    history.operations.insert(0, push_record);
    history.save_to(Some(history_path.clone())).unwrap();

    let pull_conv = ConversationSummary::new(
        "session-2".to_string(),
        "path/conv2.jsonl".to_string(),
        Some("2025-01-01T11:00:00Z".to_string()),
        3,
        SyncOperation::Modified,
    )
    .unwrap();

    let pull_record = claude_code_sync::history::OperationRecord::new(
        OperationType::Pull,
        Some("main".to_string()),
        vec![pull_conv],
    );

    let mut history = OperationHistory::from_path(Some(history_path.clone())).unwrap();
    history.operations.insert(0, pull_record);
    history.save_to(Some(history_path.clone())).unwrap();

    let push_conv2 = ConversationSummary::new(
        "session-3".to_string(),
        "path/conv3.jsonl".to_string(),
        Some("2025-01-01T12:00:00Z".to_string()),
        7,
        SyncOperation::Modified,
    )
    .unwrap();

    let push_record2 = claude_code_sync::history::OperationRecord::new(
        OperationType::Push,
        Some("main".to_string()),
        vec![push_conv2],
    );

    let mut history = OperationHistory::from_path(Some(history_path.clone())).unwrap();
    history.operations.insert(0, push_record2);
    history.save_to(Some(history_path.clone())).unwrap();

    let history = OperationHistory::from_path(Some(history_path.clone())).unwrap();
    assert_eq!(history.len(), 3);

    let operations = history.list_operations();
    assert_eq!(operations[0].operation_type, OperationType::Push);
    assert_eq!(operations[1].operation_type, OperationType::Pull);
    assert_eq!(operations[2].operation_type, OperationType::Push);

    let last_op = history.get_last_operation().unwrap();
    assert_eq!(last_op.operation_type, OperationType::Push);
    assert_eq!(last_op.affected_conversations[0].session_id, "session-3");

    let last_pull = history
        .get_last_operation_by_type(OperationType::Pull)
        .unwrap();
    assert_eq!(last_pull.affected_conversations[0].session_id, "session-2");

    assert_eq!(last_op.branch.as_deref(), Some("main"));
    assert_eq!(last_op.affected_conversations.len(), 1);

    let stats = last_op.operation_stats();
    assert_eq!(stats.get(&SyncOperation::Modified), Some(&1));

    let reloaded = OperationHistory::from_path(Some(history_path)).unwrap();
    assert_eq!(reloaded.len(), 3);
    assert_eq!(
        reloaded.list_operations()[0].operation_type,
        OperationType::Push
    );
}

#[test]
fn test_with_real_test_data() {
    let test_data = Path::new(TEST_DATA_DIR);

    if !test_data.exists() {
        eprintln!("Skipping test_with_real_test_data: test data directory not found");
        return;
    }

    let sessions = discover_test_sessions(test_data).unwrap();

    assert!(
        sessions.len() >= 5,
        "Expected at least 5 test sessions, found {}",
        sessions.len()
    );

    for session in &sessions {
        assert!(
            !session.session_id.is_empty(),
            "Session ID should not be empty"
        );
        assert!(
            !session.load_entries().unwrap().is_empty(),
            "Session should have entries"
        );
        assert!(
            session.file_path.is_file(),
            "File path should name the transcript"
        );

        let _message_count = session.message_count();

        let hash = session.content_hash();
        assert!(!hash.is_empty(), "Session should have content hash");
    }

    let temp_dir = TempDir::new().unwrap();

    for session in &sessions {
        let dest_path = temp_dir
            .path()
            .join(format!("{}.jsonl", session.session_id));
        session.copy_to(&dest_path).unwrap();

        let reloaded = ConversationSession::from_file(&dest_path).unwrap();
        assert_eq!(reloaded.session_id, session.session_id);
        assert_eq!(reloaded.message_count(), session.message_count());
        assert_eq!(reloaded.content_hash(), session.content_hash());
    }
}

#[test]
fn test_snapshot_with_multiple_files() {
    let test_dir = TempDir::new().unwrap();
    let snapshots_dir = test_dir.path().join("snapshots");

    let files = vec![
        (
            "conv1.jsonl",
            r#"{"type":"user","uuid":"1","sessionId":"s1","timestamp":"2025-01-01T00:00:00Z"}"#,
        ),
        (
            "conv2.jsonl",
            r#"{"type":"user","uuid":"2","sessionId":"s2","timestamp":"2025-01-01T00:00:00Z"}"#,
        ),
        (
            "conv3.jsonl",
            r#"{"type":"user","uuid":"3","sessionId":"s3","timestamp":"2025-01-01T00:00:00Z"}"#,
        ),
    ];

    let mut file_paths = Vec::new();
    for (name, content) in &files {
        let path = test_dir.path().join(name);
        fs::write(&path, content).unwrap();
        file_paths.push(path);
    }

    let snapshot = Snapshot::create(OperationType::Pull, &file_paths, None).unwrap();

    assert_eq!(snapshot.files.len(), 3);

    let snapshot_path = snapshot.save_to_disk(Some(&snapshots_dir)).unwrap();
    let loaded = Snapshot::load_from_disk(&snapshot_path).unwrap();

    assert_eq!(loaded.files.len(), 3);

    for (name, _) in &files {
        let path = test_dir.path().join(name);
        fs::write(&path, "modified").unwrap();
    }

    loaded.restore_with_base(Some(test_dir.path())).unwrap();

    for (name, original_content) in &files {
        let path = test_dir.path().join(name);
        let content = fs::read_to_string(&path).unwrap();
        assert_eq!(content, *original_content);
    }
}

#[test]
fn test_concurrent_push_pull_operations() {
    let test_dir = TempDir::new().unwrap();
    let history_path = test_dir.path().join("history.json");

    let mut history = OperationHistory::from_path(Some(history_path.clone())).unwrap();

    for i in 0..10 {
        let op_type = if i % 2 == 0 {
            OperationType::Push
        } else {
            OperationType::Pull
        };

        let conv = ConversationSummary::new(
            format!("session-{i}"),
            format!("path/conv{i}.jsonl"),
            Some(format!("2025-01-01T{i:02}:00:00Z")),
            i + 1,
            SyncOperation::Modified,
        )
        .unwrap();

        let record = claude_code_sync::history::OperationRecord::new(
            op_type,
            Some("main".to_string()),
            vec![conv],
        );

        history.add_operation(record).unwrap();
    }

    assert_eq!(history.len(), 10);

    let operations = history.list_operations();
    for (idx, op) in operations.iter().enumerate() {
        let expected_session_id = format!("session-{}", 9 - idx);
        assert_eq!(op.affected_conversations[0].session_id, expected_session_id);
    }
}

#[test]
fn test_push_on_new_repo_without_commits() {
    let temp_dir = TempDir::new().unwrap();
    let repo_path = temp_dir.path();

    let repo = GitRepo::init(repo_path).unwrap();

    let commit_result = repo.current_commit_hash();
    assert!(commit_result.is_err(), "New repo should have no commits");

    fs::write(repo_path.join("test.txt"), "hello").unwrap();
    repo.stage_all().unwrap();

    repo.commit("Initial commit").unwrap();

    let hash = repo.current_commit_hash().unwrap();
    assert!(!hash.is_empty());
}

#[test]
fn test_operation_record_with_no_commit_hash() {
    use claude_code_sync::history::OperationRecord;

    let conv = ConversationSummary::new(
        "test-session".to_string(),
        "path/test.jsonl".to_string(),
        Some("2025-01-01T00:00:00Z".to_string()),
        10,
        SyncOperation::Added,
    )
    .unwrap();

    let mut record =
        OperationRecord::new(OperationType::Push, Some("main".to_string()), vec![conv]);

    assert!(record.commit_hash.is_none());

    record.commit_hash = None;
    assert!(record.commit_hash.is_none());

    record.commit_hash = Some("abc123".to_string());
    assert_eq!(record.commit_hash, Some("abc123".to_string()));
}

fn transcript(session_id: &str, uuids: &[&str]) -> String {
    uuids
        .iter()
        .enumerate()
        .map(|(minute, uuid)| {
            format!(
                "{{\"type\":\"user\",\"uuid\":\"{uuid}\",\"sessionId\":\"{session_id}\",\"timestamp\":\"2025-01-01T00:0{minute}:00Z\"}}\n"
            )
        })
        .collect()
}

fn conflict_copies(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().contains("-conflict-"))
        .collect()
}

#[test]
#[serial_test::serial]
fn test_keep_both_saves_each_projects_own_remote_copy_once() {
    use claude_code_sync::sync::pull_history;
    use claude_code_sync::VerbosityLevel;

    let root = TempDir::new().unwrap();
    let repo_path = root.path().join("repo");
    let claude = root.path().join("claude");
    let config = root.path().join("cfg");
    fs::create_dir_all(config.join("claude-code-sync")).unwrap();
    let repo = GitRepo::init(&repo_path).unwrap();
    let state = SyncState {
        sync_repo_path: repo_path.clone(),
        has_remote: false,
        is_cloned_repo: false,
    };
    fs::write(
        config.join("claude-code-sync/state.json"),
        serde_json::to_string_pretty(&state).unwrap(),
    )
    .unwrap();
    fs::write(
        config.join("claude-code-sync/config.toml"),
        toml::to_string_pretty(&common::every_project_filter()).unwrap(),
    )
    .unwrap();

    let session_id = "agent-a1b2";
    let projects: [(&str, &[&str]); 2] = [
        ("-work-alpha", &["r1", "r2"]),
        ("-work-beta", &["r1", "r2", "r3"]),
    ];
    for (project, remote_uuids) in projects {
        let remote_file = repo_path
            .join("projects")
            .join(project)
            .join(format!("{session_id}.jsonl"));
        fs::create_dir_all(remote_file.parent().unwrap()).unwrap();
        fs::write(&remote_file, transcript(session_id, remote_uuids)).unwrap();

        let local_file = claude
            .join("projects")
            .join(project)
            .join(format!("{session_id}.jsonl"));
        fs::create_dir_all(local_file.parent().unwrap()).unwrap();
        fs::write(&local_file, transcript(session_id, &["l1"])).unwrap();
    }
    repo.stage_all().unwrap();
    repo.commit("remote transcripts").unwrap();

    let _restore = common::EnvRestore::capture();
    common::point_env_at(root.path(), &claude, &config);
    for (project, _) in projects {
        let local_file = claude
            .join("projects")
            .join(project)
            .join(format!("{session_id}.jsonl"));
        common::make_unmergeable_behind_the_summary_cache(&claude.join("projects"), &local_file);
    }

    pull_history(false, None, false, VerbosityLevel::Quiet).unwrap();

    let conflicts_dir = config.join("claude-code-sync/conflicts");
    for (project, remote_uuids) in projects {
        let left_in_projects = conflict_copies(&claude.join("projects").join(project));
        assert!(
            left_in_projects.is_empty(),
            "{project}: a copy in the Claude projects folder gets pushed: {left_in_projects:?}"
        );
        let copies = conflict_copies(&conflicts_dir.join(project));
        assert_eq!(copies.len(), 1, "{project}: {copies:?}");
        assert_eq!(
            fs::read_to_string(&copies[0]).unwrap(),
            transcript(session_id, remote_uuids),
            "{project} must get its own remote version, not the other project's"
        );
    }

    let history = OperationHistory::load().unwrap();
    let last_pull = history
        .get_last_operation_by_type(OperationType::Pull)
        .unwrap();
    let mut recorded_copies: Vec<(String, usize)> = last_pull
        .affected_conversations
        .iter()
        .filter(|summary| summary.operation == SyncOperation::Conflict)
        .map(|summary| {
            let project = Path::new(&summary.project_path)
                .parent()
                .and_then(Path::file_name)
                .unwrap()
                .to_string_lossy()
                .to_string();
            (project, summary.message_count)
        })
        .collect();
    recorded_copies.sort();
    assert_eq!(
        recorded_copies,
        vec![
            ("-work-alpha".to_string(), 2),
            ("-work-beta".to_string(), 3)
        ],
        "each copy is recorded with its own remote version"
    );

    std::thread::sleep(std::time::Duration::from_millis(1100));
    pull_history(false, None, false, VerbosityLevel::Quiet).unwrap();

    for (project, _) in projects {
        let copies = conflict_copies(&conflicts_dir.join(project));
        assert_eq!(
            copies.len(),
            1,
            "{project}: a second pull must not save the same remote version again: {copies:?}"
        );
    }
}

struct PullFixture {
    root: TempDir,
    _restore: common::EnvRestore,
    local_file: PathBuf,
}

impl PullFixture {
    fn config_dir(&self) -> PathBuf {
        self.root.path().join("cfg/claude-code-sync")
    }

    fn pull(&self) -> anyhow::Result<claude_code_sync::sync::PullOutcome> {
        claude_code_sync::sync::pull_history(
            false,
            None,
            false,
            claude_code_sync::VerbosityLevel::Quiet,
        )
    }
}

fn pull_fixture(
    filter: claude_code_sync::filter::FilterConfig,
    remote: &str,
    local: &str,
) -> PullFixture {
    let root = TempDir::new().unwrap();
    let repo_path = root.path().join("repo");
    let claude = root.path().join("claude");
    let config = root.path().join("cfg");
    fs::create_dir_all(config.join("claude-code-sync")).unwrap();
    let repo = GitRepo::init(&repo_path).unwrap();
    let state = SyncState {
        sync_repo_path: repo_path.clone(),
        has_remote: false,
        is_cloned_repo: false,
    };
    fs::write(
        config.join("claude-code-sync/state.json"),
        serde_json::to_string_pretty(&state).unwrap(),
    )
    .unwrap();
    fs::write(
        config.join("claude-code-sync/config.toml"),
        toml::to_string_pretty(&filter).unwrap(),
    )
    .unwrap();

    let remote_file = repo_path.join("projects/-work-alpha/s1.jsonl");
    fs::create_dir_all(remote_file.parent().unwrap()).unwrap();
    fs::write(&remote_file, remote).unwrap();
    repo.stage_all().unwrap();
    repo.commit("remote transcript").unwrap();

    let local_file = claude.join("projects/-work-alpha/s1.jsonl");
    if !local.is_empty() {
        fs::create_dir_all(local_file.parent().unwrap()).unwrap();
        fs::write(&local_file, local).unwrap();
    }

    let restore = common::EnvRestore::capture();
    common::point_env_at(root.path(), &claude, &config);
    PullFixture {
        root,
        _restore: restore,
        local_file,
    }
}

#[test]
#[serial_test::serial]
fn pull_merges_into_a_local_transcript_over_the_size_limit() {
    let local = transcript("s1", &["1", "2", "3", "4", "5"]);
    let remote = transcript("s1", &["1", "2", "r"]);
    let remote_only_line = remote.lines().nth(2).unwrap();
    let filter = claude_code_sync::filter::FilterConfig {
        max_file_size_bytes: (remote.len() + 10) as u64,
        ..common::every_project_filter()
    };
    let fixture = pull_fixture(filter, &remote, &local);

    fixture.pull().unwrap();

    assert_eq!(
        fs::read_to_string(&fixture.local_file).unwrap(),
        format!("{local}{remote_only_line}\n")
    );
}

fn last_pull_snapshot() -> Option<PathBuf> {
    OperationHistory::load()
        .unwrap()
        .get_last_operation_by_type(OperationType::Pull)
        .and_then(|record| record.snapshot_path.clone())
}

fn reordered_lines(text: &str, order: &[usize]) -> String {
    let lines: Vec<&str> = text.lines().collect();
    order
        .iter()
        .map(|index| format!("{}\n", lines[*index]))
        .collect()
}

#[test]
#[serial_test::serial]
fn pull_settles_a_transcript_that_holds_the_same_lines_as_the_repo() {
    let remote_in_other_order = transcript("s1", &["1", "2", "a", "b"]);
    let held_in_other_order = reordered_lines(&remote_in_other_order, &[0, 1, 3, 2]);
    let held_once = transcript("s1", &["1", "2", "a"]);
    let remote_with_duplicate = reordered_lines(&held_once, &[0, 1, 2, 2]);
    let cases = [
        ("other order", remote_in_other_order, held_in_other_order),
        ("repo duplicate", remote_with_duplicate, held_once),
    ];

    for (name, remote, local) in cases {
        let fixture = pull_fixture(common::every_project_filter(), &remote, &local);

        fixture.pull().unwrap();

        assert_eq!(
            fs::read_to_string(&fixture.local_file).unwrap(),
            local,
            "{name}"
        );
        assert_eq!(last_pull_snapshot(), None, "{name}: nothing to snapshot");
    }
}

#[test]
#[serial_test::serial]
fn pull_skips_a_local_transcript_over_the_size_limit_that_holds_every_repo_line() {
    let local = transcript("s1", &["1", "2", "3", "4", "5"]);
    let remote = transcript("s1", &["1", "2", "3"]);
    let filter = claude_code_sync::filter::FilterConfig {
        max_file_size_bytes: (remote.len() + 10) as u64,
        ..common::every_project_filter()
    };
    let fixture = pull_fixture(filter, &remote, &local);

    fixture.pull().unwrap();

    assert_eq!(fs::read_to_string(&fixture.local_file).unwrap(), local);
    assert_eq!(last_pull_snapshot(), None);
}

#[test]
#[serial_test::serial]
fn pull_writes_nothing_when_it_cannot_save_the_snapshot_first() {
    let local = transcript("s1", &["1", "2", "3"]);
    let remote = transcript("s1", &["1", "2", "r"]);
    let fixture = pull_fixture(common::every_project_filter(), &remote, &local);
    fs::write(fixture.config_dir().join("snapshots"), "not a directory").unwrap();

    let pulled = fixture.pull();

    assert!(pulled.is_err());
    assert_eq!(fs::read_to_string(&fixture.local_file).unwrap(), local);
}

#[test]
#[serial_test::serial]
fn pull_sets_an_unreadable_history_aside_instead_of_overwriting_it() {
    let remote = transcript("s1", &["1", "2"]);
    let fixture = pull_fixture(common::every_project_filter(), &remote, "");
    let unreadable_history = "{\"operations\":[{\"timestamp\":\"bad\"}]}";
    let history_path = fixture.config_dir().join("operation-history.json");
    fs::write(&history_path, unreadable_history).unwrap();

    fixture.pull().unwrap();

    let set_aside: Vec<String> = fs::read_dir(fixture.config_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.to_string_lossy().contains(".corrupt-"))
        .map(|path| fs::read_to_string(path).unwrap())
        .collect();
    let history = OperationHistory::from_path(Some(history_path)).unwrap();
    assert_eq!(set_aside, vec![unreadable_history.to_string()]);
    assert_eq!(history.len(), 1);
}

#[test]
#[serial_test::serial]
fn undo_removes_a_keep_both_copy_saved_in_a_config_dir_outside_home() {
    let local = transcript("s1", &["l1"]);
    let remote = transcript("s1", &["r1", "r2"]);
    let fixture = pull_fixture(common::every_project_filter(), &remote, &local);
    let claude = fixture.root.path().join("claude");
    std::env::set_var("HOME", &claude);
    common::make_unmergeable_behind_the_summary_cache(
        &claude.join("projects"),
        &fixture.local_file,
    );
    let copies_dir = fixture.config_dir().join("conflicts/-work-alpha");

    fixture.pull().unwrap();

    let copies = conflict_copies(&copies_dir);
    assert_eq!(copies.len(), 1, "{copies:?}");
    let copy_name = copies[0].file_name().unwrap().to_string_lossy().to_string();
    let history = OperationHistory::load().unwrap();
    let recorded: Vec<String> = history
        .get_last_operation_by_type(OperationType::Pull)
        .unwrap()
        .affected_conversations
        .iter()
        .filter(|summary| summary.operation == SyncOperation::Conflict)
        .map(|summary| summary.project_path.clone())
        .collect();
    assert_eq!(recorded, vec![format!("conflicts/-work-alpha/{copy_name}")]);

    undo_pull(None, None).unwrap();

    assert!(conflict_copies(&copies_dir).is_empty());
}

#[test]
#[serial_test::serial]
fn pull_defers_a_live_transcript_ending_in_a_line_still_being_written() {
    let half_written = r#"{"type":"user","uuid":"l2","sess"#;
    let local = format!("{}{half_written}", transcript("s1", &["1"]));
    let remote = transcript("s1", &["1", "r"]);
    let fixture = pull_fixture(common::every_project_filter(), &remote, &local);

    fixture.pull().unwrap();

    assert_eq!(fs::read_to_string(&fixture.local_file).unwrap(), local);
    let copies = conflict_copies(&fixture.config_dir().join("conflicts/-work-alpha"));
    assert!(copies.is_empty(), "{copies:?}");
}

#[test]
#[serial_test::serial]
fn undo_removes_a_transcript_two_repo_folders_created_in_one_pull() {
    let mut filter = common::every_project_filter();
    filter
        .project_map
        .insert("alpha".to_string(), PathBuf::from("/work/alpha"));
    let fixture = pull_fixture(filter, &transcript("s1", &["1"]), "");
    let repo_path = fixture.root.path().join("repo");
    let mapped_copy = repo_path.join("projects/alpha/s1.jsonl");
    fs::create_dir_all(mapped_copy.parent().unwrap()).unwrap();
    fs::write(&mapped_copy, transcript("s1", &["1", "2"])).unwrap();
    let repo = GitRepo::open(&repo_path).unwrap();
    repo.stage_all().unwrap();
    repo.commit("the same transcript under its mapped id")
        .unwrap();

    fixture.pull().unwrap();
    assert_eq!(
        ConversationSession::from_file(&fixture.local_file)
            .unwrap()
            .message_count(),
        2
    );

    undo_pull(None, None).unwrap();

    assert!(!fixture.local_file.exists());
}
