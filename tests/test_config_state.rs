mod common;

use anyhow::Result;
use claude_code_sync::config::ConfigManager;
use claude_code_sync::filter::{FilterConfig, LocalFolderNames};
use claude_code_sync::sync::{MultiRepoState, SyncState};
use common::ConfigEnv;
use serial_test::serial;
use std::path::PathBuf;

#[test]
#[serial]
fn test_config_manager_paths() -> Result<()> {
    let _env = ConfigEnv::new();

    let config_dir = ConfigManager::config_dir()?;
    assert!(config_dir.to_string_lossy().contains("claude-code-sync"));

    let state_file = ConfigManager::state_file_path()?;
    assert!(state_file.ends_with("state.json"));

    let filter_config = ConfigManager::filter_config_path()?;
    assert!(filter_config.ends_with("config.toml"));

    let history = ConfigManager::operation_history_path()?;
    assert!(history.ends_with("operation-history.json"));

    let snapshots = ConfigManager::snapshots_dir()?;
    assert!(snapshots.ends_with("snapshots"));

    let repo = ConfigManager::default_repo_dir()?;
    assert!(repo.ends_with("repo"));

    Ok(())
}

#[test]
#[serial]
fn test_default_repo_dir_exists() -> Result<()> {
    let _env = ConfigEnv::new();

    let default_dir = ConfigManager::default_repo_dir()?;
    assert!(default_dir.ends_with("repo"));
    assert!(default_dir.to_string_lossy().contains("claude-code-sync"));

    Ok(())
}

#[test]
#[serial]
fn test_ensure_config_dir_creates_directory() -> Result<()> {
    let _env = ConfigEnv::new();

    let config_dir = ConfigManager::ensure_config_dir()?;
    assert!(config_dir.exists());
    assert!(config_dir.is_dir());

    Ok(())
}

#[test]
#[serial]
fn test_filter_config_save_and_load() -> Result<()> {
    let _env = ConfigEnv::new();

    let config = FilterConfig {
        exclude_attachments: true,
        exclude_older_than_days: Some(30),
        ..Default::default()
    };
    config.save()?;

    let loaded = FilterConfig::load()?;
    assert!(loaded.exclude_attachments);
    assert_eq!(loaded.exclude_older_than_days, Some(30));

    Ok(())
}

#[test]
#[serial]
fn test_multiple_config_operations() -> Result<()> {
    let _env = ConfigEnv::new();

    let _loaded = FilterConfig::load()?;

    let config = FilterConfig {
        exclude_attachments: true,
        exclude_older_than_days: Some(99),
        ..Default::default()
    };
    config.save()?;

    let loaded2 = FilterConfig::load()?;
    assert!(loaded2.exclude_attachments);
    assert_eq!(loaded2.exclude_older_than_days, Some(99));

    Ok(())
}

#[test]
#[serial]
fn test_load_repairs_a_zero_max_file_size() -> Result<()> {
    let env = ConfigEnv::new();

    std::fs::write(
        env.config_dir().join("config.toml"),
        "max_file_size_bytes = 0\n",
    )?;

    let loaded = FilterConfig::load()?;

    assert_ne!(
        loaded.max_file_size_bytes, 0,
        "load must repair a 0-byte limit rather than return it"
    );

    let projects_dir = env.join("projects");
    let transcript = projects_dir.join("-proj").join("session.jsonl");
    std::fs::create_dir_all(transcript.parent().unwrap())?;
    std::fs::write(&transcript, b"x")?;
    assert!(loaded.should_include_transcript(
        &projects_dir,
        &transcript,
        &mut LocalFolderNames::new()
    ));

    Ok(())
}

#[test]
fn test_filter_config_with_attachments() -> Result<()> {
    let config = FilterConfig {
        exclude_attachments: true,
        ..Default::default()
    };
    let projects_dir = PathBuf::from("/nonexistent-projects");
    let includes_transcript = |name: &str| {
        let transcript = projects_dir.join("-proj").join(name);
        config.should_include_transcript(&projects_dir, &transcript, &mut LocalFolderNames::new())
    };

    assert!(includes_transcript("session.jsonl"));

    assert!(!includes_transcript("image.png"));
    assert!(!includes_transcript("document.pdf"));
    assert!(!includes_transcript("video.mp4"));

    Ok(())
}

#[test]
#[serial]
fn test_sync_state_with_cloned_flag() -> Result<()> {
    let env = ConfigEnv::new();
    let mut state = MultiRepoState::new_default_repo(PathBuf::from("/tmp/test-repo"), true);
    for repo in state.repos.values_mut() {
        repo.is_cloned_repo = true;
    }

    let serialized = serde_json::to_string(&state)?;
    assert!(serialized.contains("is_cloned_repo"));
    assert!(serialized.contains("true"));

    env.write_state_json(&serialized);
    let loaded = SyncState::load()?;
    assert_eq!(loaded.sync_repo_path, PathBuf::from("/tmp/test-repo"));
    assert!(loaded.has_remote);
    assert!(loaded.is_cloned_repo);

    Ok(())
}

#[test]
#[serial]
fn test_sync_state_without_cloned_flag_defaults_to_false() -> Result<()> {
    let env = ConfigEnv::new();
    env.write_state_json(
        r#"{
        "version": 2,
        "active_repo": "default",
        "repos": {
            "default": {
                "name": "default",
                "sync_repo_path": "/tmp/test-repo",
                "has_remote": true
            }
        }
    }"#,
    );

    let state = SyncState::load()?;
    assert!(state.has_remote);
    assert!(!state.is_cloned_repo);

    Ok(())
}
