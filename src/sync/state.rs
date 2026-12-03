use anyhow::{anyhow, bail, Context, Result};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

const STATE_VERSION: u32 = 2;

const DEFAULT_REPO_NAME: &str = "default";

#[derive(Debug)]
pub struct SyncState {
    pub sync_repo_path: PathBuf,

    pub has_remote: bool,

    pub is_cloned_repo: bool,
}

impl SyncState {
    pub fn load() -> Result<Self> {
        let multi_state = MultiRepoState::load()?;
        let active = multi_state
            .repos
            .get(&multi_state.active_repo)
            .ok_or_else(|| {
                anyhow!(
                    "Active repository '{}' not found in state",
                    multi_state.active_repo
                )
            })?;

        Ok(SyncState {
            sync_repo_path: active.sync_repo_path.clone(),
            has_remote: active.has_remote,
            is_cloned_repo: active.is_cloned_repo,
        })
    }

    fn state_file_path() -> Result<PathBuf> {
        crate::config::ConfigManager::state_file_path()
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct RepoConfig {
    pub name: String,

    pub sync_repo_path: PathBuf,

    pub has_remote: bool,

    #[serde(default)]
    pub is_cloned_repo: bool,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_url: Option<String>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct MultiRepoState {
    #[serde(default = "default_version")]
    pub version: u32,

    pub active_repo: String,

    pub repos: HashMap<String, RepoConfig>,
}

fn default_version() -> u32 {
    STATE_VERSION
}

fn describe_unsupported_state(state_path: &Path) -> String {
    format!(
        "Unsupported sync state format in {}. Run 'claude-code-sync init' to set up sync again.",
        state_path.display()
    )
}

impl MultiRepoState {
    pub fn new_default_repo(sync_repo_path: PathBuf, has_remote: bool) -> Self {
        let repo_config = RepoConfig {
            name: DEFAULT_REPO_NAME.to_string(),
            sync_repo_path,
            has_remote,
            is_cloned_repo: false,
            remote_url: None,
            description: None,
        };

        MultiRepoState {
            version: STATE_VERSION,
            active_repo: DEFAULT_REPO_NAME.to_string(),
            repos: HashMap::from([(DEFAULT_REPO_NAME.to_string(), repo_config)]),
        }
    }

    pub fn load() -> Result<Self> {
        let state_path = SyncState::state_file_path()?;

        if !state_path.exists() {
            return Err(anyhow!(
                "Sync not initialized. Run 'claude-code-sync init' first."
            ));
        }

        let content = fs::read_to_string(&state_path).context("Failed to read sync state")?;

        let state: MultiRepoState = serde_json::from_str(&content)
            .with_context(|| describe_unsupported_state(&state_path))?;

        if state.version < STATE_VERSION {
            bail!(describe_unsupported_state(&state_path));
        }

        Ok(state)
    }

    pub fn save(&self) -> Result<()> {
        let state_path = SyncState::state_file_path()?;

        self.save_to(&state_path)
    }

    pub fn save_to(&self, state_path: &Path) -> Result<()> {
        if let Some(parent) = state_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let content =
            serde_json::to_string_pretty(self).context("Failed to serialize multi-repo state")?;

        fs::write(state_path, content).context("Failed to write multi-repo state")?;

        Ok(())
    }
}
