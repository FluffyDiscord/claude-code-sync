use anyhow::{bail, Context, Result};
use colored::Colorize;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

pub type LocalFolderNames = HashMap<String, String>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_older_than_days: Option<u32>,

    #[serde(default)]
    pub include_patterns: Vec<String>,

    #[serde(default)]
    pub exclude_patterns: Vec<String>,

    #[serde(default = "default_max_file_size")]
    pub max_file_size_bytes: u64,

    #[serde(default)]
    pub exclude_attachments: bool,

    #[serde(default)]
    pub enable_lfs: bool,

    #[serde(default = "default_lfs_patterns")]
    pub lfs_patterns: Vec<String>,

    #[serde(default = "default_sync_subdirectory")]
    pub sync_subdirectory: String,

    #[serde(default)]
    pub use_project_name_only: bool,

    #[serde(default)]
    pub sync_artifacts: crate::artifacts::registry::ArtifactToggles,

    #[serde(default)]
    pub project_map: crate::project_map::ProjectMap,

    #[serde(default = "default_mapped_projects_only")]
    pub mapped_projects_only: bool,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub purge_older_than_days: Option<u32>,

    #[serde(default)]
    pub purge_after_sync: bool,

    #[serde(default)]
    pub warn_each_skipped_file: bool,

    #[serde(default)]
    pub merge_tool: String,

    #[serde(default)]
    pub prefer_merge_tool: bool,
}

fn default_lfs_patterns() -> Vec<String> {
    Vec::new()
}

fn default_max_file_size() -> u64 {
    10 * 1024 * 1024
}

fn default_sync_subdirectory() -> String {
    "projects".to_string()
}

fn default_mapped_projects_only() -> bool {
    true
}

impl Default for FilterConfig {
    fn default() -> Self {
        FilterConfig {
            exclude_older_than_days: None,
            include_patterns: Vec::new(),
            exclude_patterns: Vec::new(),
            max_file_size_bytes: default_max_file_size(),
            exclude_attachments: false,
            enable_lfs: false,
            lfs_patterns: default_lfs_patterns(),
            sync_subdirectory: default_sync_subdirectory(),
            use_project_name_only: false,
            sync_artifacts: Default::default(),
            project_map: Default::default(),
            mapped_projects_only: default_mapped_projects_only(),
            purge_older_than_days: None,
            purge_after_sync: false,
            warn_each_skipped_file: false,
            merge_tool: String::new(),
            prefer_merge_tool: false,
        }
    }
}

impl FilterConfig {
    pub fn load() -> Result<Self> {
        let mut config = Self::load_as_written()?;
        let has_absolute_patterns = config
            .include_patterns
            .iter()
            .chain(&config.exclude_patterns)
            .any(|pattern| is_absolute_pattern(pattern));
        if has_absolute_patterns {
            let projects_dir = crate::sync::discovery::claude_projects_dir()?;
            config.relativize_patterns(&projects_dir, dirs::home_dir().as_deref())?;
        }
        Ok(config)
    }

    fn relativize_patterns(&mut self, projects_dir: &Path, home_dir: Option<&Path>) -> Result<()> {
        let mut unmapped = Vec::new();
        let patterns = self
            .include_patterns
            .iter_mut()
            .chain(self.exclude_patterns.iter_mut());
        for pattern in patterns {
            if !is_absolute_pattern(pattern) {
                continue;
            }
            match pattern_relative_to(pattern, projects_dir, home_dir) {
                Some(relative) => *pattern = relative,
                None => unmapped.push(pattern.clone()),
            }
        }
        if unmapped.is_empty() {
            return Ok(());
        }
        let config_path = Self::config_path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "config.toml".to_string());
        bail!(
            "Project patterns {unmapped:?} are absolute paths outside {}. Patterns now match \
             `<project folder>/<file>` relative to that directory, so these would match nothing \
             and stop filtering. Rewrite them in {config_path} or with \
             `claude-code-sync config --include-projects ... --exclude-projects ...`",
            projects_dir.display()
        );
    }

    fn load_as_written() -> Result<Self> {
        let config_path = Self::config_path()?;

        if !config_path.exists() {
            return Ok(Self::default());
        }

        let content = fs::read_to_string(&config_path)
            .with_context(|| format!("Failed to read config file: {}", config_path.display()))?;

        let mut config: FilterConfig =
            toml::from_str(&content).context("Failed to parse config file")?;

        if config.max_file_size_bytes == 0 {
            let default = default_max_file_size();
            eprintln!(
                "{} max_file_size_bytes is 0 in {}, which would exclude every file. \
                 Falling back to {} MB. Run `claude-code-sync config` to set it.",
                "!".yellow(),
                config_path.display(),
                default / (1024 * 1024),
            );
            config.max_file_size_bytes = default;
        }

        Ok(config)
    }

    pub fn save(&self) -> Result<()> {
        let config_path = Self::config_path()?;

        if let Some(parent) = config_path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("Failed to create config directory: {}", parent.display())
            })?;
        }

        let content = toml::to_string_pretty(self).context("Failed to serialize config")?;

        fs::write(&config_path, content)
            .with_context(|| format!("Failed to write config file: {}", config_path.display()))?;

        Ok(())
    }

    fn config_path() -> Result<PathBuf> {
        crate::config::ConfigManager::filter_config_path()
    }

    pub fn should_include_transcript(
        &self,
        projects_dir: &Path,
        file_path: &Path,
        local_folder_names: &mut LocalFolderNames,
    ) -> bool {
        let relative = file_path.strip_prefix(projects_dir).unwrap_or(file_path);
        let pattern_path = self.pattern_path(relative, local_folder_names);
        self.fits_file_limits(file_path) && self.matches_patterns(&pattern_path)
    }

    fn pattern_path(&self, relative: &Path, local_folder_names: &mut LocalFolderNames) -> String {
        let mut parts = relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned());
        let Some(project_dir) = parts.next() else {
            return String::new();
        };
        let local_folder_name = local_folder_names
            .entry(project_dir)
            .or_insert_with_key(|project_dir| self.find_local_folder_name(project_dir))
            .clone();
        std::iter::once(local_folder_name)
            .chain(parts)
            .collect::<Vec<_>>()
            .join("/")
    }

    fn find_local_folder_name(&self, project_dir: &str) -> String {
        let local_projects_dir = crate::sync::discovery::claude_projects_dir().unwrap_or_default();
        let local_project_dir =
            crate::project_map::local_project_dir(self, &local_projects_dir, project_dir);
        local_project_dir
            .as_deref()
            .and_then(Path::file_name)
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| project_dir.to_string())
    }

    fn matches_patterns(&self, path_text: &str) -> bool {
        let is_excluded = self
            .exclude_patterns
            .iter()
            .any(|pattern| glob_match(pattern, path_text));
        if is_excluded {
            return false;
        }
        let includes_everything = self.include_patterns.is_empty();
        includes_everything
            || self
                .include_patterns
                .iter()
                .any(|pattern| glob_match(pattern, path_text))
    }

    fn fits_file_limits(&self, file_path: &Path) -> bool {
        if self.exclude_attachments {
            if let Some(ext) = file_path.extension() {
                if ext != "jsonl" {
                    return false;
                }
            }
        }

        if let Ok(metadata) = fs::metadata(file_path) {
            if metadata.len() > self.max_file_size_bytes {
                return false;
            }
        }

        if let Some(max_days) = self.exclude_older_than_days {
            if let Ok(metadata) = fs::metadata(file_path) {
                if let Ok(modified) = metadata.modified() {
                    let age = std::time::SystemTime::now()
                        .duration_since(modified)
                        .unwrap_or_default();

                    let max_age = std::time::Duration::from_secs((max_days as u64) * 24 * 60 * 60);
                    if age > max_age {
                        return false;
                    }
                }
            }
        }

        true
    }

    pub fn validate(&self) -> Result<()> {
        if self.sync_subdirectory == crate::artifacts::registry::ARTIFACTS_SUBDIR {
            bail!(
                "sync_subdirectory cannot be '{}': that directory is reserved \
                 for artifact sync",
                crate::artifacts::registry::ARTIFACTS_SUBDIR
            );
        }
        let subdirectory = Path::new(&self.sync_subdirectory);
        let escapes = subdirectory.is_absolute()
            || subdirectory
                .components()
                .any(|part| matches!(part, std::path::Component::ParentDir));
        if escapes || self.sync_subdirectory == "." {
            bail!(
                "sync_subdirectory must be a directory inside the repository, got '{}'",
                self.sync_subdirectory
            );
        }
        if self.max_file_size_bytes == 0 {
            bail!(
                "max_file_size_bytes cannot be 0: every file would be filtered out \
                 and nothing would ever sync"
            );
        }
        crate::merge_tool::split_command(&self.merge_tool)?;
        crate::project_map::validate(&self.project_map)?;
        Ok(())
    }
}

fn is_absolute_pattern(pattern: &str) -> bool {
    pattern.starts_with('/') || pattern.starts_with('~') || Path::new(pattern).is_absolute()
}

fn pattern_relative_to(
    pattern: &str,
    projects_dir: &Path,
    home_dir: Option<&Path>,
) -> Option<String> {
    let expanded = match pattern.strip_prefix('~') {
        Some(after_tilde) if after_tilde.is_empty() || after_tilde.starts_with(['/', '\\']) => {
            format!("{}{after_tilde}", home_dir?.display())
        }
        Some(_) => return None,
        None => pattern.to_string(),
    };
    let expanded = expanded.replace('\\', "/");
    let projects_prefix = projects_dir.to_string_lossy().replace('\\', "/");
    let rest = expanded.strip_prefix(projects_prefix.trim_end_matches('/'))?;
    let relative = match rest.strip_prefix('/') {
        Some(inside) => inside,
        None if rest.is_empty() || rest.starts_with('*') => rest,
        None => return None,
    };
    let matched_by_containment = !pattern.contains('*');
    if matched_by_containment {
        return Some(format!("{relative}*"));
    }
    Some(relative.to_string())
}

fn glob_match(pattern: &str, text: &str) -> bool {
    if pattern.contains('*') {
        let parts: Vec<_> = pattern.split('*').collect();
        if parts.len() == 2 {
            text.starts_with(parts[0]) && text.ends_with(parts[1])
        } else {
            let mut pos = 0;
            for (i, part) in parts.iter().enumerate() {
                if part.is_empty() {
                    continue;
                }
                if i == 0 {
                    if !text[pos..].starts_with(part) {
                        return false;
                    }
                    pos += part.len();
                } else if i == parts.len() - 1 {
                    return text[pos..].ends_with(part);
                } else if let Some(idx) = text[pos..].find(part) {
                    pos += idx + part.len();
                } else {
                    return false;
                }
            }
            true
        }
    } else {
        text.contains(pattern)
    }
}

pub fn update_project_map(add: &[String], remove: &[String]) -> Result<()> {
    let mut config = FilterConfig::load()?;

    for id in remove {
        if config.project_map.remove(id.trim()).is_none() {
            println!("{}", format!("No mapping named {id:?}").yellow());
        }
    }
    for entry in add {
        crate::project_map::add_mapping(&mut config.project_map, entry)?;
    }

    config.validate()?;
    config.save()?;

    println!("{}", "Project map:".green());
    for (id, path) in &config.project_map {
        println!("  {} -> {}", id.cyan(), path.display());
    }
    Ok(())
}

pub fn configure_purge(older_than_days: Option<u32>, after_sync: Option<bool>) -> Result<()> {
    let mut config = FilterConfig::load()?;

    if let Some(days) = older_than_days {
        if days < crate::purge::MINIMUM_RETENTION_DAYS {
            bail!(
                "purge_older_than_days must be at least {} days",
                crate::purge::MINIMUM_RETENTION_DAYS
            );
        }
        config.purge_older_than_days = Some(days);
        println!(
            "{}",
            format!("Purge transcripts older than {days} days").green()
        );
    }
    if let Some(after_sync) = after_sync {
        config.purge_after_sync = after_sync;
        println!(
            "{}",
            format!(
                "Purge as part of sync: {}",
                if after_sync { "enabled" } else { "disabled" }
            )
            .green()
        );
    }

    config.validate()?;
    config.save()?;
    Ok(())
}

pub fn set_warn_each_skipped_file(each_file: bool) -> Result<()> {
    let mut config = FilterConfig::load()?;
    config.warn_each_skipped_file = each_file;
    config.validate()?;
    config.save()?;

    println!(
        "{}",
        format!(
            "Skipped files: {}",
            if each_file {
                "one warning each"
            } else {
                "one combined warning"
            }
        )
        .green()
    );
    Ok(())
}

pub fn set_mapped_projects_only(mapped_only: bool) -> Result<()> {
    let mut config = FilterConfig::load()?;
    config.mapped_projects_only = mapped_only;
    config.validate()?;
    config.save()?;

    println!(
        "{}",
        format!("Projects pulled: {}", projects_pulled_label(mapped_only)).green()
    );
    let nothing_is_mapped = config.project_map.is_empty();
    let pulls_nothing = mapped_only && nothing_is_mapped;
    if pulls_nothing {
        println!(
            "{}",
            "No project is mapped yet, so pull takes no transcripts. Map one: \
             claude-code-sync config --map-project <path>"
                .yellow()
        );
    }
    Ok(())
}

fn projects_pulled_label(mapped_only: bool) -> &'static str {
    if mapped_only {
        "mapped only"
    } else {
        "all"
    }
}

pub fn set_merge_tool(command: &str) -> Result<()> {
    let mut config = FilterConfig::load()?;
    config.merge_tool = command.trim().to_string();
    config.validate()?;
    config.save()?;

    if config.merge_tool.is_empty() {
        println!("{}", "Merge tool cleared".green());
    } else {
        println!("{}", format!("Merge tool: {}", config.merge_tool).green());
    }
    Ok(())
}

pub fn set_prefer_merge_tool(prefer: bool) -> Result<()> {
    let mut config = FilterConfig::load()?;
    config.prefer_merge_tool = prefer;
    config.validate()?;
    config.save()?;

    let has_merge_tool = crate::merge_tool::has_merge_tool(&config.merge_tool);
    let starting_option = crate::merge_tool::describe_starting_option(prefer, has_merge_tool);
    println!("{}", format!("Prompts start on: {starting_option}").green());
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn update_config(
    exclude_older_than: Option<u32>,
    include_projects: Option<String>,
    exclude_projects: Option<String>,
    exclude_attachments: Option<bool>,
    enable_lfs: Option<bool>,
    lfs_patterns: Option<String>,
    sync_subdirectory: Option<String>,
    use_project_name_only: Option<bool>,
    enable_artifacts: Option<String>,
    disable_artifacts: Option<String>,
) -> Result<()> {
    let mut config = FilterConfig::load_as_written()?;

    if let Some(days) = exclude_older_than {
        config.exclude_older_than_days = Some(days);
        println!(
            "{}",
            format!("Set exclude_older_than_days to {days} days").green()
        );
    }

    if let Some(includes) = include_projects {
        config.include_patterns = includes
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        println!(
            "{}",
            format!("Set include patterns: {:?}", config.include_patterns).green()
        );
    }

    if let Some(excludes) = exclude_projects {
        config.exclude_patterns = excludes
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        println!(
            "{}",
            format!("Set exclude patterns: {:?}", config.exclude_patterns).green()
        );
    }

    if let Some(exclude_att) = exclude_attachments {
        config.exclude_attachments = exclude_att;
        println!("{}", format!("Exclude attachments: {exclude_att}").green());
    }

    if let Some(lfs) = enable_lfs {
        config.enable_lfs = lfs;
        println!(
            "{}",
            format!("Git LFS: {}", if lfs { "enabled" } else { "disabled" }).green()
        );
    }

    if let Some(patterns) = lfs_patterns {
        config.lfs_patterns = patterns
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        println!(
            "{}",
            format!("Set LFS patterns: {:?}", config.lfs_patterns).green()
        );
    }

    if let Some(subdir) = sync_subdirectory {
        let subdir_trimmed = subdir.trim().to_string();
        if subdir_trimmed.is_empty() {
            bail!("Sync subdirectory cannot be empty");
        }
        config.sync_subdirectory = subdir_trimmed;
        println!(
            "{}",
            format!("Set sync subdirectory: {}", config.sync_subdirectory).green()
        );
    }

    if let Some(project_name_only) = use_project_name_only {
        config.use_project_name_only = project_name_only;
        println!(
            "{}",
            format!(
                "Use project name only: {}",
                if project_name_only {
                    "enabled (multi-device mode)"
                } else {
                    "disabled (full path mode)"
                }
            )
            .green()
        );
    }

    if let Some(names) = enable_artifacts {
        apply_artifact_toggles(&mut config, &names, true)?;
    }

    if let Some(names) = disable_artifacts {
        apply_artifact_toggles(&mut config, &names, false)?;
    }

    config.validate()?;

    config.save()?;
    println!("{}", "Configuration saved successfully!".green().bold());

    Ok(())
}

fn apply_artifact_toggles(config: &mut FilterConfig, names: &str, value: bool) -> Result<()> {
    use crate::artifacts::registry::{find_by_name, ArtifactToggles, CategoryId};

    let verb = if value { "Enabled" } else { "Disabled" };

    for name in names.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if name == "all" {
            if value {
                let hooks = config.sync_artifacts.is_enabled(CategoryId::Hooks);
                config.sync_artifacts = ArtifactToggles::all_but_hooks();
                config.sync_artifacts.set_enabled(CategoryId::Hooks, hooks);
                println!(
                    "{}",
                    "Enabled all artifact categories (hooks only by name: --enable-artifacts hooks)"
                        .green()
                );
            } else {
                config.sync_artifacts = ArtifactToggles::default();
                println!("{}", format!("{verb} all artifact categories").green());
            }
            continue;
        }
        if name == "attachments" {
            bail!("Attachments are controlled by --exclude-attachments, not an artifact toggle");
        }
        let Some(desc) = find_by_name(name) else {
            let valid: Vec<&str> = crate::artifacts::registry::toggleable()
                .map(|d| d.name)
                .collect::<Vec<_>>();
            bail!(
                "Unknown artifact category '{}'. Valid names: {}, all",
                name,
                valid.join(", ")
            );
        };
        config.sync_artifacts.set_enabled(desc.id, value);
        println!("{}", format!("{verb} artifact category: {name}").green());
        if value && desc.id == CategoryId::Hooks {
            println!(
                "{}",
                "Warning: hooks run code. Every machine syncing this repository will run \
                 whatever scripts it holds; enable this only for a repository you control."
                    .yellow()
                    .bold()
            );
        }
    }

    Ok(())
}

pub fn show_config() -> Result<()> {
    let config = FilterConfig::load()?;

    println!("{}", "Current Filter Configuration:".bold());
    println!(
        "  {}: {}",
        "Exclude older than".cyan(),
        config
            .exclude_older_than_days
            .map(|d| format!("{d} days"))
            .unwrap_or_else(|| "Not set".to_string())
    );
    println!(
        "  {}: {}",
        "Include patterns".cyan(),
        if config.include_patterns.is_empty() {
            "None (all included)".to_string()
        } else {
            config.include_patterns.join(", ")
        }
    );
    println!(
        "  {}: {}",
        "Exclude patterns".cyan(),
        if config.exclude_patterns.is_empty() {
            "None".to_string()
        } else {
            config.exclude_patterns.join(", ")
        }
    );
    println!(
        "  {}: {} bytes ({:.2} MB)",
        "Max file size".cyan(),
        config.max_file_size_bytes,
        config.max_file_size_bytes as f64 / (1024.0 * 1024.0)
    );
    println!(
        "  {}: {}",
        "Exclude attachments".cyan(),
        if config.exclude_attachments {
            "Yes (only .jsonl files)".green()
        } else {
            "No (all files)".yellow()
        }
    );
    println!(
        "  {}: {}",
        "Git LFS".cyan(),
        if config.enable_lfs {
            format!("Enabled (patterns: {})", config.lfs_patterns.join(", ")).green()
        } else {
            "Disabled".yellow()
        }
    );
    println!(
        "  {}: {}",
        "Sync subdirectory".cyan(),
        config.sync_subdirectory.green()
    );
    println!(
        "  {}: {}",
        "Use project name only".cyan(),
        if config.use_project_name_only {
            "Yes (multi-device mode)".green()
        } else {
            "No (full path mode)".yellow()
        }
    );

    println!(
        "  {}: {}",
        "Warn for each skipped file".cyan(),
        if config.warn_each_skipped_file {
            "Yes (a line per file)".green()
        } else {
            "No (one combined warning)".yellow()
        }
    );

    println!(
        "  {}: {}",
        "Merge tool".cyan(),
        if config.merge_tool.is_empty() {
            "none (terminal picker only)".yellow()
        } else {
            config.merge_tool.green()
        }
    );

    let has_merge_tool = crate::merge_tool::has_merge_tool(&config.merge_tool);
    let starting_option =
        crate::merge_tool::describe_starting_option(config.prefer_merge_tool, has_merge_tool);
    println!(
        "  {}: {}",
        "Prefer merge tool".cyan(),
        if config.prefer_merge_tool {
            format!("Yes (prompts start on {starting_option})").green()
        } else {
            "No".yellow()
        }
    );

    println!(
        "  {}: {}",
        "Purge transcripts older than".cyan(),
        match config.purge_older_than_days {
            Some(days) => format!("{days} days").green(),
            None => "default (180 days, or Claude Code's own window if longer)".green(),
        }
    );
    println!(
        "  {}: {}",
        "Purge as part of sync".cyan(),
        if config.purge_after_sync {
            "Yes".green()
        } else {
            "No (run `claude-code-sync purge`)".yellow()
        }
    );

    println!("  {}:", "Project map".cyan());
    if config.project_map.is_empty() {
        println!(
            "    {}",
            "empty (projects sync under their encoded path)".yellow()
        );
    }
    for (id, path) in &config.project_map {
        println!("    {} -> {}", id.cyan(), path.display());
    }
    println!(
        "  {}: {}",
        "Projects pulled".cyan(),
        projects_pulled_label(config.mapped_projects_only).cyan()
    );

    println!("  {}:", "Artifact sync".cyan());
    for desc in crate::artifacts::registry::toggleable() {
        let state = if config.sync_artifacts.is_enabled(desc.id) {
            "enabled".green()
        } else {
            "disabled".yellow()
        };
        println!(
            "    {}: {} — {}",
            desc.name,
            state,
            desc.description.dimmed()
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {

    #[test]
    fn enabling_all_artifacts_leaves_hooks_to_be_named() {
        use crate::artifacts::registry::CategoryId;

        let mut config = FilterConfig::default();
        apply_artifact_toggles(&mut config, "all", true).unwrap();
        assert!(config.sync_artifacts.is_enabled(CategoryId::Skills));
        assert!(!config.sync_artifacts.is_enabled(CategoryId::Hooks));

        apply_artifact_toggles(&mut config, "hooks", true).unwrap();
        assert!(config.sync_artifacts.is_enabled(CategoryId::Hooks));
        apply_artifact_toggles(&mut config, "all", true).unwrap();
        assert!(
            config.sync_artifacts.is_enabled(CategoryId::Hooks),
            "`all` does not switch hooks back off either"
        );
    }

    use super::*;

    const UNUSED_PROJECTS_DIR: &str = "/nonexistent-projects";

    fn includes_transcript_in(config: &FilterConfig, projects_dir: &Path, relative: &str) -> bool {
        let transcript = projects_dir.join(relative);
        config.should_include_transcript(projects_dir, &transcript, &mut LocalFolderNames::new())
    }

    fn includes_transcript(config: &FilterConfig, relative: &str) -> bool {
        includes_transcript_in(config, Path::new(UNUSED_PROJECTS_DIR), relative)
    }

    #[test]
    fn enabling_lfs_leaves_transcripts_out_of_it() {
        let config: FilterConfig = toml::from_str("enable_lfs = true").unwrap();

        assert!(config.lfs_patterns.is_empty());
        assert!(FilterConfig::default().lfs_patterns.is_empty());
    }

    #[test]
    fn warn_each_skipped_file_survives_a_toml_round_trip() {
        let config = FilterConfig {
            warn_each_skipped_file: true,
            ..Default::default()
        };

        let serialized = toml::to_string(&config).unwrap();
        let reloaded: FilterConfig = toml::from_str(&serialized).unwrap();

        assert!(reloaded.warn_each_skipped_file);
        assert!(
            !FilterConfig::default().warn_each_skipped_file,
            "combined warnings are the default"
        );
    }

    #[test]
    fn a_config_written_before_the_key_existed_still_loads() {
        let older_config: FilterConfig = toml::from_str("max_file_size_bytes = 1024").unwrap();

        assert!(!older_config.warn_each_skipped_file);
    }

    #[test]
    fn test_validate_rejects_zero_max_file_size() {
        let config = FilterConfig {
            max_file_size_bytes: 0,
            ..Default::default()
        };

        let err = config
            .validate()
            .expect_err("a 0-byte size limit must not validate")
            .to_string();
        assert!(err.contains("max_file_size_bytes"), "unexpected: {err}");
    }

    #[test]
    fn test_validate_accepts_a_positive_max_file_size() {
        let config = FilterConfig {
            max_file_size_bytes: 1,
            ..Default::default()
        };
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_zero_max_file_size_excludes_every_real_file() {
        let projects_dir = tempfile::tempdir().unwrap();
        let project_dir = projects_dir.path().join("-proj");
        fs::create_dir(&project_dir).unwrap();
        fs::write(project_dir.join("session.jsonl"), b"x").unwrap();

        let default_config = FilterConfig::default();
        assert!(
            includes_transcript_in(&default_config, projects_dir.path(), "-proj/session.jsonl"),
            "sanity: the default config includes this file"
        );

        let broken = FilterConfig {
            max_file_size_bytes: 0,
            ..Default::default()
        };
        assert!(
            !includes_transcript_in(&broken, projects_dir.path(), "-proj/session.jsonl"),
            "a 0-byte limit excludes every non-empty file — this is the damage"
        );
    }

    #[test]
    fn test_glob_match() {
        assert!(glob_match("*test*", "this is a test"));
        assert!(glob_match("test*", "testing"));
        assert!(glob_match("*test", "this is a test"));
        assert!(!glob_match("test*", "no match"));
    }

    #[test]
    fn test_filter_config_default() {
        let config = FilterConfig::default();
        assert_eq!(config.exclude_older_than_days, None);
        assert!(config.include_patterns.is_empty());
        assert!(config.exclude_patterns.is_empty());
        assert!(!config.exclude_attachments);
        assert_eq!(config.max_file_size_bytes, 10 * 1024 * 1024);
    }

    #[test]
    fn test_exclude_attachments_filter() {
        let config_include_all = FilterConfig::default();

        assert!(includes_transcript(
            &config_include_all,
            "-proj/session.jsonl"
        ));

        assert!(includes_transcript(&config_include_all, "-proj/image.png"));
        assert!(includes_transcript(
            &config_include_all,
            "-proj/document.pdf"
        ));

        let config_exclude = FilterConfig {
            exclude_attachments: true,
            ..Default::default()
        };

        assert!(includes_transcript(&config_exclude, "-proj/session.jsonl"));
        assert!(includes_transcript(
            &config_exclude,
            "-proj/session/subagents/agent.jsonl"
        ));

        assert!(!includes_transcript(&config_exclude, "-proj/image.png"));
        assert!(!includes_transcript(&config_exclude, "-proj/image.jpg"));
        assert!(!includes_transcript(&config_exclude, "-proj/document.pdf"));
        assert!(!includes_transcript(&config_exclude, "-proj/archive.zip"));
        assert!(!includes_transcript(&config_exclude, "-proj/video.mp4"));
        assert!(!includes_transcript(
            &config_exclude,
            "-proj/nested/file.jpg"
        ));
    }

    #[test]
    fn test_exclude_attachments_with_patterns() {
        let config = FilterConfig {
            exclude_attachments: true,
            exclude_patterns: vec!["*test*".to_string()],
            ..Default::default()
        };

        assert!(!includes_transcript(&config, "-path-prod/image.png"));

        assert!(!includes_transcript(&config, "-path-test/session.jsonl"));

        assert!(includes_transcript(&config, "-path-prod/session.jsonl"));
    }

    #[test]
    fn test_filter_config_serialization() {
        let config = FilterConfig {
            exclude_attachments: true,
            exclude_older_than_days: Some(30),
            ..Default::default()
        };

        let serialized = toml::to_string(&config).unwrap();
        assert!(serialized.contains("exclude_attachments"));

        let deserialized: FilterConfig = toml::from_str(&serialized).unwrap();
        assert!(deserialized.exclude_attachments);
        assert_eq!(deserialized.exclude_older_than_days, Some(30));
    }
}
